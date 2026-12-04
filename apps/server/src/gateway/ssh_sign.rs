//! Decision 165-3: what the server checks before it signs for an agent's
//! ssh connection, and the signing itself. Pure: no store, no I/O.
//!
//! The agent never holds the key, so a signature is the only thing it can
//! ask for, and the server makes it only for a real ssh login to a host the
//! person allowed: the connection must carry `session-bind@openssh.com`
//! records whose signatures verify, every bound host key must be in the
//! credential's `allowed_hosts`, and the data must be the userauth request
//! for the last bound session id and this very key. A signature over
//! anything else, or toward any other server, is refused.

use rsa::signature::{RandomizedSigner, SignatureEncoding, Signer, Verifier};
use ssh_key::private::KeypairData;
use ssh_key::{Algorithm, HashAlg, PrivateKey, PublicKey};

pub const MAX_BINDS: usize = 16;
pub const MAX_DATA_BYTES: usize = 16 * 1024;
const FLAG_RSA_SHA2_256: u32 = 2;
const FLAG_RSA_SHA2_512: u32 = 4;
const SSH_MSG_USERAUTH_REQUEST: u8 = 50;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bind {
    pub hostkey: Vec<u8>,
    pub session_id: Vec<u8>,
    pub signature: Vec<u8>,
    pub is_forwarding: bool,
}

/// Why a signature was refused. `code` is stable: it is the agent-visible
/// reason and the audit row's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    NoBind,
    BadBind,
    HostNotAllowed,
    NotUserauth,
    SessionMismatch,
    KeyMismatch,
    WeakAlgorithm,
    /// The last bind is for a forwarded agent: Storm's keys are not forwarded.
    Forwarded,
    /// A second direct bind on one connection.
    Rebind,
    RateLimited,
}

impl Refusal {
    pub fn code(self) -> &'static str {
        match self {
            Self::NoBind => "no_bind",
            Self::BadBind => "bad_bind",
            Self::HostNotAllowed => "host_not_allowed",
            Self::NotUserauth => "not_userauth",
            Self::SessionMismatch => "session_mismatch",
            Self::KeyMismatch => "key_mismatch",
            Self::WeakAlgorithm => "weak_algorithm",
            Self::Forwarded => "forwarded",
            Self::Rebind => "rebind",
            Self::RateLimited => "rate_limited",
        }
    }
}

/// What a passed check found: the host key the login goes to.
#[derive(Debug, PartialEq, Eq)]
pub struct Checked {
    pub destination: String,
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

#[cfg(test)]
fn put_string(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend((bytes.len() as u32).to_be_bytes());
    out.extend(bytes);
}

/// The host key blobs of a credential's `allowed_hosts` lines.
fn allowed_blobs(allowed_hosts: &[String]) -> Vec<Vec<u8>> {
    allowed_hosts
        .iter()
        .filter_map(|line| line.split_whitespace().nth(2))
        .filter_map(|b64| data_encoding::BASE64.decode(b64.as_bytes()).ok())
        .collect()
}

fn bind_verifies(bind: &Bind) -> Option<PublicKey> {
    let hostkey = PublicKey::from_bytes(&bind.hostkey).ok()?;
    let signature = ssh_key::Signature::try_from(bind.signature.as_slice()).ok()?;
    Verifier::verify(&hostkey, &bind.session_id, &signature).ok()?;
    Some(hostkey)
}

pub fn fingerprint(hostkey: &[u8]) -> String {
    PublicKey::from_bytes(hostkey).map_or_else(
        |_| "unknown".into(),
        |k| k.fingerprint(HashAlg::Sha256).to_string(),
    )
}

/// Everything that must hold before `data` is signed with the key whose
/// public blob is `public_blob`. The first failure is the reason.
pub fn check(
    binds: &[Bind],
    allowed_hosts: &[String],
    public_blob: &[u8],
    data: &[u8],
) -> Result<Checked, Refusal> {
    let last = binds.last().ok_or(Refusal::NoBind)?;
    if binds.len() > MAX_BINDS {
        return Err(Refusal::BadBind);
    }
    let allowed = allowed_blobs(allowed_hosts);
    for bind in binds {
        bind_verifies(bind).ok_or(Refusal::BadBind)?;
        if !allowed.contains(&bind.hostkey) {
            return Err(Refusal::HostNotAllowed);
        }
    }
    if last.is_forwarding {
        return Err(Refusal::Forwarded);
    }
    if binds.iter().filter(|b| !b.is_forwarding).count() > 1 {
        return Err(Refusal::Rebind);
    }
    let userauth = parse_userauth(data).ok_or(Refusal::NotUserauth)?;
    if userauth.session_id != last.session_id {
        return Err(Refusal::SessionMismatch);
    }
    if userauth.hostkey.is_some_and(|h| h != last.hostkey) {
        return Err(Refusal::NotUserauth);
    }
    if userauth.key_blob != public_blob {
        return Err(Refusal::KeyMismatch);
    }
    Ok(Checked {
        destination: fingerprint(&last.hostkey),
    })
}

struct Userauth<'a> {
    session_id: &'a [u8],
    key_blob: &'a [u8],
    /// `publickey-hostbound-v00@openssh.com` also signs the server's host key.
    hostkey: Option<&'a [u8]>,
}

/// RFC 4252 §7: `string session id, byte 50, string user, string
/// "ssh-connection", string "publickey", boolean TRUE, string algorithm,
/// string key blob`, and nothing after. OpenSSH 8.9 and later name the method
/// `publickey-hostbound-v00@openssh.com` and add `string server host key`.
fn parse_userauth(data: &[u8]) -> Option<Userauth<'_>> {
    let mut r = Reader(data);
    let session_id = r.string()?;
    (r.u8()? == SSH_MSG_USERAUTH_REQUEST).then_some(())?;
    r.string()?;
    (r.string()? == b"ssh-connection").then_some(())?;
    let hostbound = match r.string()? {
        b"publickey" => false,
        b"publickey-hostbound-v00@openssh.com" => true,
        _ => return None,
    };
    (r.u8()? == 1).then_some(())?;
    r.string()?;
    let key_blob = r.string()?;
    let hostkey = if hostbound { Some(r.string()?) } else { None };
    r.0.is_empty().then_some(())?;
    Some(Userauth {
        session_id,
        key_blob,
        hostkey,
    })
}

/// ssh-key's own conversion passes `p` twice instead of `p` and `q`.
fn rsa_private(pair: &ssh_key::private::RsaKeypair) -> Option<rsa::RsaPrivateKey> {
    use rsa::BigUint;
    let big = |m: &ssh_key::Mpint| BigUint::try_from(m).ok();
    rsa::RsaPrivateKey::from_components(
        big(&pair.public.n)?,
        big(&pair.public.e)?,
        big(&pair.private.d)?,
        vec![big(&pair.private.p)?, big(&pair.private.q)?],
    )
    .ok()
}

#[derive(Debug, PartialEq, Eq)]
pub enum SignError {
    Refused(Refusal),
    /// The stored key does not parse or cannot sign: never the value.
    Unusable,
}

/// The signature blob (`string algorithm, string signature`) over `data`.
/// An rsa key signs with SHA-256 or SHA-512 as the flags ask, never SHA-1.
pub fn sign(pem: &str, flags: u32, data: &[u8]) -> Result<Vec<u8>, SignError> {
    let key = PrivateKey::from_openssh(pem).map_err(|_| SignError::Unusable)?;
    let signature = match key.key_data() {
        KeypairData::Rsa(pair) => {
            let wants_256 = flags & FLAG_RSA_SHA2_256 != 0;
            let wants_512 = flags & FLAG_RSA_SHA2_512 != 0;
            let private = rsa_private(pair).ok_or(SignError::Unusable)?;
            let (hash, raw) = match (wants_256, wants_512) {
                (true, false) => (
                    HashAlg::Sha256,
                    rsa::pkcs1v15::SigningKey::<sha2::Sha256>::new(private)
                        .try_sign_with_rng(&mut rsa::rand_core::OsRng, data)
                        .map(|s| s.to_vec()),
                ),
                (false, true) => (
                    HashAlg::Sha512,
                    rsa::pkcs1v15::SigningKey::<sha2::Sha512>::new(private)
                        .try_sign_with_rng(&mut rsa::rand_core::OsRng, data)
                        .map(|s| s.to_vec()),
                ),
                _ => return Err(SignError::Refused(Refusal::WeakAlgorithm)),
            };
            let raw = raw.map_err(|_| SignError::Unusable)?;
            ssh_key::Signature::new(Algorithm::Rsa { hash: Some(hash) }, raw)
                .map_err(|_| SignError::Unusable)?
        }
        _ => key.try_sign(data).map_err(|_| SignError::Unusable)?,
    };
    Vec::<u8>::try_from(signature).map_err(|_| SignError::Unusable)
}

const REFUSAL_EVERY: std::time::Duration = std::time::Duration::from_secs(60);
const LEDGER_MAX: usize = 4096;

/// Which audit rows signing has written already: a refusal at most once a
/// minute per (session, credential, reason), a use once per (session,
/// credential, destination).
#[derive(Default)]
pub struct Ledger {
    refused: std::collections::HashMap<(String, String, &'static str), std::time::Instant>,
    used: std::collections::HashSet<(String, String, String)>,
    signs: std::collections::HashMap<(String, String), (std::time::Instant, u32)>,
}

/// Signatures per (session, credential) per minute: a login takes a handful.
pub const SIGNS_PER_MINUTE: u32 = 60;

impl Ledger {
    pub fn refusal_is_new(
        &mut self,
        session: &str,
        credential: &str,
        reason: &'static str,
    ) -> bool {
        let now = std::time::Instant::now();
        if self.refused.len() >= LEDGER_MAX {
            self.refused
                .retain(|_, at| now.duration_since(*at) < REFUSAL_EVERY);
        }
        if self.refused.len() >= LEDGER_MAX {
            return false;
        }
        let key = (session.to_string(), credential.to_string(), reason);
        match self.refused.get(&key) {
            Some(at) if now.duration_since(*at) < REFUSAL_EVERY => false,
            _ => {
                self.refused.insert(key, now);
                true
            }
        }
    }

    /// Counts one signature; `false` once the minute's allowance is spent.
    pub fn sign_allowed(&mut self, session: &str, credential: &str) -> bool {
        let now = std::time::Instant::now();
        if self.signs.len() >= LEDGER_MAX {
            self.signs
                .retain(|_, (from, _)| now.duration_since(*from) < REFUSAL_EVERY);
        }
        if self.signs.len() >= LEDGER_MAX {
            return false;
        }
        let entry = self
            .signs
            .entry((session.to_string(), credential.to_string()))
            .or_insert((now, 0));
        if now.duration_since(entry.0) >= REFUSAL_EVERY {
            *entry = (now, 0);
        }
        entry.1 += 1;
        entry.1 <= SIGNS_PER_MINUTE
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

/// The wire form of a `SIGN_RESPONSE`'s signature, for a test to build binds.
#[cfg(test)]
pub fn bind_for(host: &PrivateKey, session_id: &[u8]) -> Bind {
    let signature = host.try_sign(session_id).unwrap();
    Bind {
        hostkey: host.public_key().to_bytes().unwrap(),
        session_id: session_id.to_vec(),
        signature: Vec::<u8>::try_from(signature).unwrap(),
        is_forwarding: false,
    }
}

#[cfg(test)]
pub fn userauth_for(session_id: &[u8], user: &str, alg: &str, key_blob: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    put_string(&mut out, session_id);
    out.push(SSH_MSG_USERAUTH_REQUEST);
    put_string(&mut out, user.as_bytes());
    put_string(&mut out, b"ssh-connection");
    put_string(&mut out, b"publickey");
    out.push(1);
    put_string(&mut out, alg.as_bytes());
    put_string(&mut out, key_blob);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::provider::Secret;

    fn ed(seed: u8) -> PrivateKey {
        PrivateKey::from(ssh_key::private::Ed25519Keypair::from_seed(&[seed; 32]))
    }

    fn line(host: &PrivateKey) -> String {
        format!("example.test {}", host.public_key().to_openssh().unwrap())
    }

    fn pem(path: &str) -> (Secret, PrivateKey) {
        let text = std::fs::read_to_string(format!(
            "{}/testdata/ssh/{path}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap();
        let key = PrivateKey::from_openssh(&text).unwrap();
        (Secret::new(text), key)
    }

    fn blob(key: &PrivateKey) -> Vec<u8> {
        key.public_key().to_bytes().unwrap()
    }

    fn parse(signature: &[u8]) -> ssh_key::Signature {
        ssh_key::Signature::try_from(signature).unwrap()
    }

    #[test]
    fn a_real_login_is_checked_and_signed() {
        let host = ed(1);
        let (secret, user) = pem("ed.key");
        let session = [7u8; 32];
        let binds = [bind_for(&host, &session)];
        let data = userauth_for(&session, "git", "ssh-ed25519", &blob(&user));
        let checked = check(&binds, &[line(&host)], &blob(&user), &data).unwrap();
        assert_eq!(checked.destination, fingerprint(&blob(&host)));
        let signature = sign(secret.expose(), 0, &data).unwrap();
        Verifier::verify(user.public_key(), &data, &parse(&signature)).unwrap();
    }

    #[test]
    fn ecdsa_and_rsa_sign_and_verify() {
        let (secret, user) = pem("ec.key");
        let sig = sign(secret.expose(), 0, b"data").unwrap();
        Verifier::verify(user.public_key(), b"data", &parse(&sig)).unwrap();
        let (secret, user) = pem("rsa.key");
        for (flag, hash) in [(2, HashAlg::Sha256), (4, HashAlg::Sha512)] {
            let sig = parse(&sign(secret.expose(), flag, b"data").unwrap());
            assert_eq!(sig.algorithm(), Algorithm::Rsa { hash: Some(hash) });
            Verifier::verify(user.public_key(), b"data", &sig).unwrap();
        }
        for flags in [0, 1, 6, 8] {
            assert_eq!(
                sign(secret.expose(), flags, b"data"),
                Err(SignError::Refused(Refusal::WeakAlgorithm)),
                "{flags}"
            );
        }
    }

    fn refusal(binds: &[Bind], allowed: &[String], key: &PrivateKey, data: &[u8]) -> Refusal {
        check(binds, allowed, &blob(key), data).unwrap_err()
    }

    #[test]
    fn every_refusal_has_its_reason() {
        let host = ed(1);
        let other_host = ed(2);
        let (_, user) = pem("ed.key");
        let session = [7u8; 32];
        let allowed = [line(&host)];
        let good = bind_for(&host, &session);
        let data = userauth_for(&session, "git", "ssh-ed25519", &blob(&user));
        assert_eq!(refusal(&[], &allowed, &user, &data), Refusal::NoBind);

        let mut forged = good.clone();
        forged.session_id = vec![8u8; 32];
        assert_eq!(refusal(&[forged], &allowed, &user, &data), Refusal::BadBind);
        let mut torn = good.clone();
        torn.signature.truncate(10);
        assert_eq!(refusal(&[torn], &allowed, &user, &data), Refusal::BadBind);
        let mut swapped = good.clone();
        swapped.hostkey = blob(&other_host);
        assert_eq!(
            refusal(&[swapped], &allowed, &user, &data),
            Refusal::BadBind,
            "a host key that did not sign the session id"
        );

        let elsewhere = bind_for(&other_host, &session);
        assert_eq!(
            refusal(std::slice::from_ref(&elsewhere), &allowed, &user, &data),
            Refusal::HostNotAllowed
        );
        assert_eq!(
            refusal(&[good.clone(), elsewhere], &allowed, &user, &data),
            Refusal::HostNotAllowed,
            "every bound host, not only the last"
        );

        for junk in [
            b"not a userauth request".to_vec(),
            userauth_for(&session, "git", "ssh-ed25519", &blob(&user))
                .into_iter()
                .chain([0])
                .collect(),
        ] {
            assert_eq!(
                refusal(std::slice::from_ref(&good), &allowed, &user, &junk),
                Refusal::NotUserauth
            );
        }
        let mut password = userauth_for(&session, "git", "ssh-ed25519", &blob(&user));
        let at = password.windows(9).position(|w| w == b"publickey").unwrap();
        password[at..at + 9].copy_from_slice(b"passwordx");
        assert_eq!(
            refusal(std::slice::from_ref(&good), &allowed, &user, &password),
            Refusal::NotUserauth
        );

        let later = userauth_for(&[9u8; 32], "git", "ssh-ed25519", &blob(&user));
        assert_eq!(
            refusal(std::slice::from_ref(&good), &allowed, &user, &later),
            Refusal::SessionMismatch
        );
        let (_, rsa) = pem("rsa.key");
        assert_eq!(
            refusal(&[good], &allowed, &rsa, &data),
            Refusal::KeyMismatch
        );
    }

    #[test]
    fn a_hostbound_userauth_must_name_the_bound_host_key() {
        let host = ed(1);
        let (_, user) = pem("ed.key");
        let session = [4u8; 32];
        let bind = bind_for(&host, &session);
        let hostbound = |hostkey: &[u8]| {
            let mut data = userauth_for(&session, "git", "ssh-ed25519", &blob(&user));
            let at = data.windows(9).position(|w| w == b"publickey").unwrap();
            let name = b"publickey-hostbound-v00@openssh.com";
            let mut rewritten = data[..at - 4].to_vec();
            put_string(&mut rewritten, name);
            rewritten.extend(&data[at + 9..]);
            put_string(&mut rewritten, hostkey);
            data.clear();
            rewritten
        };
        let allowed = [line(&host)];
        check(
            std::slice::from_ref(&bind),
            &allowed,
            &blob(&user),
            &hostbound(&blob(&host)),
        )
        .unwrap();
        assert_eq!(
            check(&[bind], &allowed, &blob(&user), &hostbound(&blob(&ed(2)))),
            Err(Refusal::NotUserauth)
        );
    }

    #[test]
    fn a_forwarded_agent_and_a_second_direct_bind_are_refused() {
        let host = ed(1);
        let (_, user) = pem("ed.key");
        let session = [6u8; 32];
        let data = userauth_for(&session, "git", "ssh-ed25519", &blob(&user));
        let allowed = [line(&host)];
        let mut forwarded = bind_for(&host, &session);
        forwarded.is_forwarding = true;
        assert_eq!(
            refusal(std::slice::from_ref(&forwarded), &allowed, &user, &data),
            Refusal::Forwarded
        );
        let direct = bind_for(&host, &session);
        check(
            &[forwarded.clone(), direct.clone()],
            &allowed,
            &blob(&user),
            &data,
        )
        .unwrap();
        assert_eq!(
            refusal(&[direct.clone(), direct], &allowed, &user, &data),
            Refusal::Rebind
        );
    }

    #[test]
    fn signatures_are_limited_per_session_and_credential() {
        let mut ledger = Ledger::default();
        for _ in 0..SIGNS_PER_MINUTE {
            assert!(ledger.sign_allowed("s", "c"));
        }
        assert!(!ledger.sign_allowed("s", "c"));
        assert!(ledger.sign_allowed("s", "other"));
        assert!(ledger.sign_allowed("other", "c"));
    }

    #[test]
    fn the_last_bind_names_the_session() {
        let host = ed(1);
        let (_, user) = pem("ed.key");
        let mut first = bind_for(&host, &[1u8; 32]);
        first.is_forwarding = true;
        let last = bind_for(&host, &[2u8; 32]);
        let data = userauth_for(&[1u8; 32], "git", "ssh-ed25519", &blob(&user));
        assert_eq!(
            refusal(&[first.clone(), last.clone()], &[line(&host)], &user, &data),
            Refusal::SessionMismatch
        );
        let data = userauth_for(&[2u8; 32], "git", "ssh-ed25519", &blob(&user));
        check(&[first, last], &[line(&host)], &blob(&user), &data).unwrap();
    }

    #[test]
    fn a_host_key_matches_by_key_not_by_pattern() {
        let host = ed(1);
        let (_, user) = pem("ed.key");
        let bind = bind_for(&host, &[3u8; 32]);
        let data = userauth_for(&[3u8; 32], "git", "ssh-ed25519", &blob(&user));
        let renamed = format!(
            "elsewhere.example {}",
            host.public_key().to_openssh().unwrap()
        );
        check(&[bind], &[renamed], &blob(&user), &data).unwrap();
    }

    #[test]
    fn an_rsa_host_key_must_sign_with_sha2() {
        let (_, rsa_host) = pem("rsa.key");
        let (_, user) = pem("ed.key");
        let session = [5u8; 32];
        let sha2 = Bind {
            hostkey: blob(&rsa_host),
            session_id: session.to_vec(),
            signature: sign(pem("rsa.key").0.expose(), 2, &session).unwrap(),
            is_forwarding: false,
        };
        let data = userauth_for(&session, "git", "ssh-ed25519", &blob(&user));
        let allowed = [line(&rsa_host)];
        check(std::slice::from_ref(&sha2), &allowed, &blob(&user), &data).unwrap();
        let mut sha1 = sha2;
        let mut w = Vec::new();
        put_string(&mut w, b"ssh-rsa");
        put_string(&mut w, &[0u8; 256]);
        sha1.signature = w;
        assert_eq!(
            check(&[sha1], &allowed, &blob(&user), &data),
            Err(Refusal::BadBind)
        );
    }

    #[cfg(unix)]
    mod openssh {
        use super::*;
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;
        use std::path::Path;
        use std::process::{Command, Stdio};

        fn have(tool: &str) -> bool {
            ["/usr/bin", "/usr/sbin", "/bin", "/usr/local/bin"]
                .iter()
                .any(|d| Path::new(d).join(tool).exists())
        }

        fn frame(stream: &mut std::os::unix::net::UnixStream) -> Option<Vec<u8>> {
            let mut len = [0u8; 4];
            stream.read_exact(&mut len).ok()?;
            let mut m = vec![0u8; u32::from_be_bytes(len) as usize];
            stream.read_exact(&mut m).ok()?;
            Some(m)
        }

        fn reply(stream: &mut std::os::unix::net::UnixStream, m: &[u8]) {
            let mut out = (m.len() as u32).to_be_bytes().to_vec();
            out.extend(m);
            let _ = stream.write_all(&out);
        }

        /// The server's side of the agent protocol, as the runtime's agent
        /// speaks it: binds are kept per connection, and a sign request goes
        /// through `check` and `sign`.
        fn serve(listener: UnixListener, pem: String, public: Vec<u8>, allowed: Vec<String>) {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let (pem, public, allowed) = (pem.clone(), public.clone(), allowed.clone());
                std::thread::spawn(move || {
                    let mut binds = Vec::new();
                    while let Some(m) = frame(&mut stream) {
                        let mut r = Reader(&m[1..]);
                        match m[0] {
                            11 => {
                                let mut out = vec![12, 0, 0, 0, 1];
                                put_string(&mut out, &public);
                                put_string(&mut out, b"DEPLOY_KEY");
                                reply(&mut stream, &out);
                            }
                            27 => {
                                let _name = r.string();
                                let (hostkey, session_id, signature) = (
                                    r.string().unwrap(),
                                    r.string().unwrap(),
                                    r.string().unwrap(),
                                );
                                binds.push(Bind {
                                    hostkey: hostkey.to_vec(),
                                    session_id: session_id.to_vec(),
                                    signature: signature.to_vec(),
                                    is_forwarding: r.u8() == Some(1),
                                });
                                reply(&mut stream, &[6]);
                            }
                            13 => {
                                let (_blob, data, flags) =
                                    (r.string().unwrap(), r.string().unwrap(), r.u32().unwrap());
                                let done = check(&binds, &allowed, &public, data)
                                    .ok()
                                    .and_then(|_| sign(&pem, flags, data).ok());
                                match done {
                                    Some(sig) => {
                                        let mut out = vec![14];
                                        put_string(&mut out, &sig);
                                        reply(&mut stream, &out);
                                    }
                                    None => reply(&mut stream, &[5]),
                                }
                            }
                            _ => reply(&mut stream, &[5]),
                        }
                    }
                });
            }
        }

        fn run(dir: &Path, host_key_allowed: bool, user_key: &str) -> bool {
            let sh = |program: &str, args: &[&str]| {
                Command::new(program)
                    .args(args)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .unwrap()
                    .success()
            };
            let host = dir.join("host_key");
            assert!(sh(
                "ssh-keygen",
                &[
                    "-q",
                    "-t",
                    "ed25519",
                    "-N",
                    "",
                    "-f",
                    host.to_str().unwrap()
                ]
            ));
            let host_pub = std::fs::read_to_string(dir.join("host_key.pub")).unwrap();
            let other = dir.join("other_key");
            assert!(sh(
                "ssh-keygen",
                &[
                    "-q",
                    "-t",
                    "ed25519",
                    "-N",
                    "",
                    "-f",
                    other.to_str().unwrap()
                ]
            ));
            let other_pub = std::fs::read_to_string(dir.join("other_key.pub")).unwrap();
            let user_pub = std::fs::read_to_string(format!(
                "{}/testdata/ssh/{user_key}.pub",
                env!("CARGO_MANIFEST_DIR")
            ))
            .unwrap();
            std::fs::write(dir.join("authorized_keys"), &user_pub).unwrap();
            let port = std::net::TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port();
            std::fs::write(
                dir.join("sshd_config"),
                format!(
                    "Port {port}\nListenAddress 127.0.0.1\nHostKey {}\nAuthorizedKeysFile {}\n\
                     PidFile {}\nUsePAM no\nPasswordAuthentication no\nStrictModes no\n\
                     LogLevel ERROR\n",
                    host.display(),
                    dir.join("authorized_keys").display(),
                    dir.join("sshd.pid").display()
                ),
            )
            .unwrap();
            let mut sshd = Command::new("/usr/sbin/sshd")
                .args(["-D", "-e", "-f"])
                .arg(dir.join("sshd_config"))
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            for _ in 0..100 {
                if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            let text = std::fs::read_to_string(format!(
                "{}/testdata/ssh/{user_key}.key",
                env!("CARGO_MANIFEST_DIR")
            ))
            .unwrap();
            let public = PublicKey::from_openssh(user_pub.trim())
                .unwrap()
                .to_bytes()
                .unwrap();
            let allowed = vec![format!(
                "127.0.0.1 {}",
                if host_key_allowed {
                    host_pub.trim()
                } else {
                    other_pub.trim()
                }
            )];
            let socket = dir.join("agent.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            std::thread::spawn(move || serve(listener, text, public, allowed));
            std::fs::write(
                dir.join("known_hosts"),
                format!("[127.0.0.1]:{port} {}", host_pub.trim()),
            )
            .unwrap();
            let ok = Command::new("ssh")
                .args([
                    "-F",
                    "/dev/null",
                    "-o",
                    "BatchMode=yes",
                    "-o",
                    "StrictHostKeyChecking=yes",
                ])
                .arg("-o")
                .arg(format!(
                    "UserKnownHostsFile={}",
                    dir.join("known_hosts").display()
                ))
                .arg("-o")
                .arg(format!("IdentityAgent={}", socket.display()))
                .args([
                    "-o",
                    "PreferredAuthentications=publickey",
                    "-o",
                    "IdentitiesOnly=no",
                ])
                .args(["-o", "ConnectTimeout=10", "-p", &port.to_string()])
                .arg(format!(
                    "{}@127.0.0.1",
                    std::env::var("USER").unwrap_or_else(|_| "root".into())
                ))
                .arg("true")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap()
                .success();
            let _ = sshd.kill();
            let _ = sshd.wait();
            ok
        }

        #[test]
        fn real_openssh_logs_in_through_the_checked_signer_and_only_to_an_allowed_host() {
            if !(have("ssh") && have("sshd") && have("ssh-keygen")) {
                eprintln!("skipped: ssh, sshd and ssh-keygen are needed");
                return;
            }
            for key in ["ed", "ec", "rsa"] {
                let dir = tempdir::TempDir::new("storm-ssh-e2e").unwrap();
                assert!(
                    run(dir.path(), true, key),
                    "{key}: an allowed host key logs in"
                );
                let dir = tempdir::TempDir::new("storm-ssh-e2e").unwrap();
                assert!(
                    !run(dir.path(), false, key),
                    "{key}: another host key is refused"
                );
            }
        }
    }
}
