//! Decision 165-5: the server writes one `VAR=value` line into an env file on
//! a remote machine over ssh, with a credential the person allowed for that
//! host. The value goes server -> remote on the ssh channel's stdin and
//! nowhere else: not argv, not the command string, not a log. The remote side
//! is one fixed POSIX `sh` script that takes its inputs from stdin.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use hmac::{Hmac, Mac};
use russh::client;
use russh::keys::{HashAlg, PrivateKeyWithHashAlg, PublicKeyOrCertificate};
use sha1::Sha1;
use zeroize::Zeroizing;

pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub const TOTAL_TIMEOUT: Duration = Duration::from_secs(40);
const MAX_OUTPUT: usize = 64 * 1024;
const MAX_READBACK: usize = 1024 * 1024;
const MAX_PATH: usize = 4096;

// ---- the target --------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub user: String,
    pub host: String,
    pub port: u16,
    pub path: String,
}

pub fn valid_user(s: &str) -> bool {
    let b = s.as_bytes();
    (1..=32).contains(&b.len())
        && (b[0].is_ascii_alphanumeric() || b[0] == b'_')
        && b.iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'-'))
}

/// A DNS name, an IPv4 address or an IPv6 address (without brackets).
pub fn valid_host(s: &str) -> bool {
    if s.is_empty() || s.len() > 253 || s.starts_with(['-', '.']) {
        return false;
    }
    if s.contains(':') {
        return s.parse::<std::net::Ipv6Addr>().is_ok();
    }
    s.bytes()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_'))
}

pub fn valid_path(s: &str) -> bool {
    s.starts_with('/')
        && s.len() > 1
        && s.len() <= MAX_PATH
        && !s.ends_with('/')
        && !s.chars().any(|c| c == '\0' || c == '\n' || c == '\r')
}

pub fn valid_var(s: &str) -> bool {
    let b = s.as_bytes();
    (1..=128).contains(&b.len())
        && (b[0].is_ascii_alphabetic() || b[0] == b'_')
        && b.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_')
}

/// Three octal digits (an optional leading `0`), nothing special-bit.
pub fn normalise_mode(s: &str) -> Option<String> {
    let digits = match s.len() {
        3 => s,
        4 => s.strip_prefix('0')?,
        _ => return None,
    };
    digits
        .bytes()
        .all(|c| (b'0'..=b'7').contains(&c))
        .then(|| digits.to_string())
}

impl Target {
    pub fn new(user: &str, host: &str, port: u16, path: &str) -> Option<Self> {
        (valid_user(user) && valid_host(host) && port != 0 && valid_path(path)).then(|| Self {
            user: user.into(),
            host: host.to_ascii_lowercase(),
            port,
            path: path.into(),
        })
    }

    pub fn destination(&self) -> String {
        format!("{}@{}:{}:{}", self.user, self.host, self.port, self.path)
    }
}

// ---- quoting -----------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Quote {
    #[default]
    None,
    Single,
    Double,
}

impl Quote {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "none" => Some(Self::None),
            "single" => Some(Self::Single),
            "double" => Some(Self::Double),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unquotable {
    Newline,
    SingleQuote,
    Backtick,
    LeadingQuote,
    Hash,
}

impl Unquotable {
    pub fn text(self) -> &'static str {
        match self {
            Self::Newline => {
                "the value has a newline or NUL, which a one-line env file entry cannot hold"
            }
            Self::SingleQuote => "the value has a single quote, which --quote single cannot hold",
            Self::Backtick => "the value has a backtick, which --quote double cannot hold safely",
            Self::LeadingQuote => {
                "the value starts with a quote, which --quote none would leave to the reader to strip"
            }
            Self::Hash => {
                "the value has a # that starts a comment for some readers; use --quote single"
            }
        }
    }
}

/// What follows `VAR=` in the file. With `none` the bytes are written as they
/// are (docker's `--env-file` keeps whitespace and quotes literally), so what
/// other readers would reinterpret is refused rather than guessed at.
pub fn quote(value: &str, mode: Quote) -> Result<Zeroizing<Vec<u8>>, Unquotable> {
    if value.contains(['\n', '\r', '\0']) {
        return Err(Unquotable::Newline);
    }
    let mut out = Zeroizing::new(Vec::with_capacity(value.len() + 8));
    match mode {
        Quote::None => {
            if value.starts_with(['\'', '"', '#']) {
                return Err(if value.starts_with('#') {
                    Unquotable::Hash
                } else {
                    Unquotable::LeadingQuote
                });
            }
            if value.contains(" #") || value.contains("\t#") {
                return Err(Unquotable::Hash);
            }
            out.extend_from_slice(value.as_bytes());
        }
        Quote::Single => {
            if value.contains('\'') {
                return Err(Unquotable::SingleQuote);
            }
            out.push(b'\'');
            out.extend_from_slice(value.as_bytes());
            out.push(b'\'');
        }
        Quote::Double => {
            if value.contains('`') {
                return Err(Unquotable::Backtick);
            }
            out.push(b'"');
            for b in value.bytes() {
                if matches!(b, b'\\' | b'"' | b'$') {
                    out.push(b'\\');
                }
                out.push(b);
            }
            out.push(b'"');
        }
    }
    Ok(out)
}

// ---- which host keys a credential allows for a destination -------------------

fn host_string(host: &str, port: u16) -> String {
    if port == 22 {
        host.to_string()
    } else {
        format!("[{host}]:{port}")
    }
}

fn pattern_names(pattern: &str, wanted: &str) -> bool {
    if let Some(hashed) = pattern.strip_prefix("|1|") {
        let Some((salt, hash)) = hashed.split_once('|') else {
            return false;
        };
        let (Ok(salt), Ok(hash)) = (
            data_encoding::BASE64.decode(salt.as_bytes()),
            data_encoding::BASE64.decode(hash.as_bytes()),
        ) else {
            return false;
        };
        let Ok(mut mac) = Hmac::<Sha1>::new_from_slice(&salt) else {
            return false;
        };
        mac.update(wanted.as_bytes());
        return mac.verify_slice(&hash).is_ok();
    }
    pattern.eq_ignore_ascii_case(wanted)
}

/// The host key blobs of the `allowed_hosts` lines that name this host and
/// port. A non-default port is written `[host]:port`, as in `known_hosts`.
pub fn allowed_blobs(allowed_hosts: &[String], host: &str, port: u16) -> Vec<Vec<u8>> {
    let wanted = host_string(&host.to_ascii_lowercase(), port);
    allowed_hosts
        .iter()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let patterns = parts.next()?;
            let blob = parts.nth(1)?;
            patterns
                .split(',')
                .any(|p| pattern_names(p, &wanted))
                .then(|| data_encoding::BASE64.decode(blob.as_bytes()).ok())
                .flatten()
        })
        .collect()
}

// ---- the remote script -------------------------------------------------------

/// Reads `path`, `var`, `mode` (`-` keeps the file's own) and the value's
/// byte length, one per line, then the value, from stdin. No single quotes:
/// the whole text is the one quoted argument of `sh -c`.
const SCRIPT: &str = r#"umask 077
fail() { echo "storm:error $1"; exit 1; }
IFS= read -r path && IFS= read -r var && IFS= read -r mode && IFS= read -r len || fail bad_input
case $len in ""|*[!0-9]*) fail bad_input;; esac
case $path in /*) ;; *) fail bad_input;; esac
case $var in ""|[!A-Za-z_]*|*[!A-Za-z0-9_]*) fail bad_input;; esac
case $mode in -|[0-7][0-7][0-7]) ;; *) fail bad_input;; esac
dir=${path%/*}
[ -n "$dir" ] || dir=/
[ -d "$dir" ] || fail no_dir
[ -w "$dir" ] || fail dir_not_writable
existed=
if [ -L "$path" ]; then fail symlink; fi
if [ -e "$path" ]; then
  [ -f "$path" ] || fail not_regular
  [ -r "$path" ] || fail unreadable
  existed=1
fi
line=$(mktemp "$dir/.storm-line-XXXXXX") || fail temp_failed
tmp=$(mktemp "$dir/.storm-new-XXXXXX") || { rm -f "$line"; fail temp_failed; }
trap "rm -f \"\$line\" \"\$tmp\"" EXIT
{ printf "%s=" "$var"; head -c "$len"; printf "\n"; } > "$line" || fail write_failed
got=$(wc -c < "$line")
set -- $got
[ "$1" -eq $((len + ${#var} + 2)) ] || fail short_input
bak=
if [ -n "$existed" ]; then
  if grep -E -e "^(export[[:space:]]+)?${var}=" -- "$path" | cmp -s - "$line"; then
    echo "storm:unchanged"
    exit 0
  fi
  bak="$path.storm-bak-$(date -u +%Y%m%dT%H%M%SZ)"
  [ -e "$bak" ] && bak="$bak.$$"
  cp -p -- "$path" "$bak" || fail backup_failed
  cp -p -- "$path" "$tmp" || fail write_failed
  chmod u+rw "$tmp" 2>/dev/null
  grep -v -E -e "^(export[[:space:]]+)?${var}=" -- "$path" > "$tmp"
  [ $? -le 1 ] || fail write_failed
fi
cat -- "$line" >> "$tmp" || fail write_failed
if [ "$mode" != "-" ]; then chmod "$mode" "$tmp" || fail chmod_failed; fi
mv -f -- "$tmp" "$path" || fail move_failed
if [ -n "$existed" ]; then echo "storm:placed $bak"; else echo "storm:created"; fi
"#;

const READBACK: &str = r#"IFS= read -r p && cat -- "$p""#;

fn command(script: &str) -> String {
    format!("sh -c '{script}'")
}

/// What the remote script said, from the fixed vocabulary it can say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Created,
    Unchanged,
    Replaced { backup: String },
}

const REMOTE_REASONS: &[&str] = &[
    "bad_input",
    "no_dir",
    "dir_not_writable",
    "symlink",
    "not_regular",
    "unreadable",
    "temp_failed",
    "write_failed",
    "short_input",
    "backup_failed",
    "chmod_failed",
    "move_failed",
];

pub fn remote_reason(reason: &str) -> &'static str {
    REMOTE_REASONS
        .iter()
        .find(|r| **r == reason)
        .copied()
        .unwrap_or("unknown")
}

pub fn parse_status(stdout: &[u8]) -> Result<Outcome, &'static str> {
    let text = String::from_utf8_lossy(stdout);
    let line = text
        .lines()
        .rev()
        .find_map(|l| l.strip_prefix("storm:"))
        .ok_or("no_status")?;
    match line.split_once(' ') {
        None if line == "created" => Ok(Outcome::Created),
        None if line == "unchanged" => Ok(Outcome::Unchanged),
        Some(("placed", backup)) => Ok(Outcome::Replaced {
            backup: backup
                .chars()
                .filter(|c| !c.is_control())
                .take(MAX_PATH + 64)
                .collect(),
        }),
        Some(("error", reason)) => Err(remote_reason(reason.trim())),
        _ => Err("no_status"),
    }
}

/// The script's stdin: four header lines, then the value.
fn frame(path: &str, var: &str, mode: Option<&str>, rest: &[u8]) -> Zeroizing<Vec<u8>> {
    let mut out = Zeroizing::new(Vec::with_capacity(rest.len() + path.len() + var.len() + 32));
    out.extend_from_slice(
        format!("{path}\n{var}\n{}\n{}\n", mode.unwrap_or("-"), rest.len()).as_bytes(),
    );
    out.extend_from_slice(rest);
    out
}

/// Whether the file's text has exactly one assignment of `var`, and it is
/// `var=` plus `rest`.
pub fn verified(content: &[u8], var: &str, rest: &[u8]) -> bool {
    let assigned = |line: &[u8]| -> Option<Vec<u8>> {
        let line = match line.strip_prefix(b"export") {
            Some(after) if after.first().is_some_and(|c| c.is_ascii_whitespace()) => {
                after.trim_ascii_start()
            }
            _ => line,
        };
        line.strip_prefix(var.as_bytes())?
            .strip_prefix(b"=")
            .map(<[u8]>::to_vec)
    };
    let mut found = content.split(|b| *b == b'\n').filter_map(assigned);
    matches!((found.next(), found.next()), (Some(one), None) if one == rest)
}

// ---- the connection ----------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaceError {
    ConnectFailed,
    HostKeyNotAllowed,
    AuthFailed,
    Remote(&'static str),
}

struct Pinned {
    allowed: Vec<Vec<u8>>,
    rejected: Arc<Mutex<bool>>,
}

impl client::Handler for Pinned {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let PublicKeyOrCertificate::PublicKey { key, .. } = key else {
            return Ok(false);
        };
        let ok = key
            .to_bytes()
            .is_ok_and(|blob| self.allowed.contains(&blob));
        if !ok {
            *self.rejected.lock().unwrap_or_else(|e| e.into_inner()) = true;
        }
        Ok(ok)
    }
}

/// An algorithm without its rsa hash: one host key serves all of them.
fn family(a: &russh::keys::Algorithm) -> russh::keys::Algorithm {
    match a {
        russh::keys::Algorithm::Rsa { .. } => russh::keys::Algorithm::Rsa { hash: None },
        other => other.clone(),
    }
}

/// The host key algorithms to offer: only those the allowed keys use, so a
/// server with several keys presents one that can be checked.
fn preferred(allowed: &[Vec<u8>]) -> russh::Preferred {
    let algorithms: Vec<_> = allowed
        .iter()
        .filter_map(|blob| russh::keys::PublicKey::from_bytes(blob).ok())
        .map(|k| family(&k.algorithm()))
        .collect();
    let mut preferred = russh::Preferred::DEFAULT;
    let keep: Vec<_> = preferred
        .key
        .iter()
        .filter(|a| algorithms.contains(&family(a)))
        .cloned()
        .collect();
    if !keep.is_empty() {
        preferred.key = keep.into();
    }
    preferred
}

struct Output {
    stdout: Zeroizing<Vec<u8>>,
}

async fn exec(
    handle: &client::Handle<Pinned>,
    command: &str,
    input: &[u8],
    cap: usize,
) -> Result<Output, PlaceError> {
    let remote = PlaceError::Remote("channel_failed");
    let mut channel = handle.channel_open_session().await.map_err(|_| remote)?;
    channel.exec(true, command).await.map_err(|_| remote)?;
    channel
        .data_bytes(input.to_vec())
        .await
        .map_err(|_| remote)?;
    channel.eof().await.map_err(|_| remote)?;
    let mut stdout = Zeroizing::new(Vec::new());
    let mut exit = None;
    let mut over = false;
    while let Some(msg) = channel.wait().await {
        match msg {
            russh::ChannelMsg::Data { data } => {
                if stdout.len() + data.len() > cap {
                    over = true;
                } else {
                    stdout.extend_from_slice(&data);
                }
            }
            russh::ChannelMsg::ExitStatus { exit_status } => exit = Some(exit_status),
            russh::ChannelMsg::Failure => return Err(remote),
            russh::ChannelMsg::Close => break,
            _ => {}
        }
    }
    if over {
        return Err(PlaceError::Remote("output_too_large"));
    }
    let _ = exit;
    Ok(Output { stdout })
}

/// Connects, checks the host key against `allowed`, logs in with `key`,
/// writes the line and reads the file back. `rest` is what follows `VAR=`.
pub async fn place(
    target: &Target,
    allowed: Vec<Vec<u8>>,
    key: russh::keys::PrivateKey,
    var: &str,
    mode: Option<&str>,
    rest: &[u8],
) -> Result<Outcome, PlaceError> {
    match tokio::time::timeout(
        TOTAL_TIMEOUT,
        place_inner(target, allowed, key, var, mode, rest),
    )
    .await
    {
        Ok(r) => r,
        Err(_) => Err(PlaceError::ConnectFailed),
    }
}

async fn place_inner(
    target: &Target,
    allowed: Vec<Vec<u8>>,
    key: russh::keys::PrivateKey,
    var: &str,
    mode: Option<&str>,
    rest: &[u8],
) -> Result<Outcome, PlaceError> {
    let config = Arc::new(client::Config {
        inactivity_timeout: Some(Duration::from_secs(30)),
        preferred: preferred(&allowed),
        ..Default::default()
    });
    let rejected = Arc::new(Mutex::new(false));
    let handler = Pinned {
        allowed,
        rejected: rejected.clone(),
    };
    let address = if target.host.contains(':') {
        format!("[{}]:{}", target.host, target.port)
    } else {
        format!("{}:{}", target.host, target.port)
    };
    let connected =
        tokio::time::timeout(CONNECT_TIMEOUT, client::connect(config, address, handler)).await;
    let mut handle = match connected {
        Ok(Ok(h)) => h,
        _ => {
            return Err(if *rejected.lock().unwrap_or_else(|e| e.into_inner()) {
                PlaceError::HostKeyNotAllowed
            } else {
                PlaceError::ConnectFailed
            });
        }
    };
    let hash = handle
        .best_supported_rsa_hash()
        .await
        .ok()
        .flatten()
        .unwrap_or(Some(HashAlg::Sha256));
    let login = handle
        .authenticate_publickey(
            &target.user,
            PrivateKeyWithHashAlg::new(Arc::new(key), hash),
        )
        .await;
    if !login.is_ok_and(|r| r.success()) {
        return Err(PlaceError::AuthFailed);
    }
    let input = frame(&target.path, var, mode, rest);
    let wrote = exec(&handle, &command(SCRIPT), &input, MAX_OUTPUT).await?;
    let outcome = parse_status(&wrote.stdout).map_err(PlaceError::Remote)?;
    let back = exec(
        &handle,
        &command(READBACK),
        format!("{}\n", target.path).as_bytes(),
        MAX_READBACK,
    )
    .await
    .map_err(|_| PlaceError::Remote("verify_unreadable"))?;
    let _ = handle
        .disconnect(russh::Disconnect::ByApplication, "", "")
        .await;
    if !verified(&back.stdout, var, rest) {
        return Err(PlaceError::Remote("verify_mismatch"));
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    fn run_script(input: &[u8]) -> (i32, String) {
        use std::io::Write;
        let mut child = Command::new("sh")
            .arg("-c")
            .arg(SCRIPT)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        let out = child.wait_with_output().unwrap();
        (
            out.status.code().unwrap(),
            String::from_utf8(out.stdout).unwrap(),
        )
    }

    fn place_file(path: &std::path::Path, var: &str, mode: Option<&str>, rest: &str) -> String {
        let (_, out) = run_script(&frame(path.to_str().unwrap(), var, mode, rest.as_bytes()));
        out
    }

    fn backups(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut found: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.to_string_lossy().contains(".storm-bak-"))
            .collect();
        found.sort();
        found
    }

    fn mode_of(path: &std::path::Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn the_command_has_no_single_quote_inside_and_no_user_data() {
        assert!(!SCRIPT.contains('\''));
        assert!(!READBACK.contains('\''));
        let c = command(SCRIPT);
        assert!(c.starts_with("sh -c '") && c.ends_with("'"));
    }

    #[test]
    fn targets_are_validated() {
        assert!(Target::new("deploy", "app.example.com", 22, "/srv/app/.env").is_some());
        assert!(Target::new("deploy", "::1", 2222, "/srv/.env").is_some());
        for (u, h, p, path) in [
            ("", "h", 22, "/x"),
            ("-u", "h", 22, "/x"),
            ("a b", "h", 22, "/x"),
            ("u", "", 22, "/x"),
            ("u", "-h", 22, "/x"),
            ("u", "h h", 22, "/x"),
            ("u", "h;rm", 22, "/x"),
            ("u", "h", 0, "/x"),
            ("u", "h", 22, "rel/x"),
            ("u", "h", 22, "/"),
            ("u", "h", 22, "/dir/"),
            ("u", "h", 22, "/a\nb"),
            ("u", "h", 22, "/a\0b"),
        ] {
            assert!(Target::new(u, h, p, path).is_none(), "{u} {h} {p} {path:?}");
        }
        assert!(valid_var("VAR_1") && valid_var("_x"));
        assert!(!valid_var("1X") && !valid_var("A-B") && !valid_var("") && !valid_var("A B"));
        assert_eq!(normalise_mode("600").as_deref(), Some("600"));
        assert_eq!(normalise_mode("0640").as_deref(), Some("640"));
        for bad in ["", "6", "6000", "1600", "689", "rw-", "4755"] {
            assert_eq!(normalise_mode(bad), None, "{bad}");
        }
    }

    #[test]
    fn quoting_follows_the_mode_and_refuses_what_it_cannot_hold() {
        let q = |v: &str, m| quote(v, m).map(|b| String::from_utf8(b.to_vec()).unwrap());
        assert_eq!(q("a b=c$d`e", Quote::None).unwrap(), "a b=c$d`e");
        assert_eq!(
            q("  lead and trail  ", Quote::None).unwrap(),
            "  lead and trail  "
        );
        assert_eq!(q("", Quote::None).unwrap(), "");
        assert_eq!(q("it's #1", Quote::Double).unwrap(), "\"it's #1\"");
        assert_eq!(
            q("a\"b\\c$d", Quote::Double).unwrap(),
            "\"a\\\"b\\\\c\\$d\""
        );
        assert_eq!(q("a\"b$c#d", Quote::Single).unwrap(), "'a\"b$c#d'");
        assert_eq!(q("a\nb", Quote::None), Err(Unquotable::Newline));
        assert_eq!(q("a\rb", Quote::Single), Err(Unquotable::Newline));
        assert_eq!(q("a\0b", Quote::Double), Err(Unquotable::Newline));
        assert_eq!(q("'x", Quote::None), Err(Unquotable::LeadingQuote));
        assert_eq!(q("\"x", Quote::None), Err(Unquotable::LeadingQuote));
        assert_eq!(q("#x", Quote::None), Err(Unquotable::Hash));
        assert_eq!(q("x #y", Quote::None), Err(Unquotable::Hash));
        assert_eq!(q("x#y", Quote::None).unwrap(), "x#y");
        assert_eq!(q("it's", Quote::Single), Err(Unquotable::SingleQuote));
        assert_eq!(q("a`b", Quote::Double), Err(Unquotable::Backtick));
    }

    #[test]
    fn host_patterns_match_exactly_plain_or_hashed() {
        let blob = |k: &str| k.to_string();
        let line = |p: &str, k: &str| format!("{p} ssh-ed25519 {}", blob(k));
        let lines = vec![
            line("app.example.com,10.0.0.5", "QUFB"),
            line("[app.example.com]:2222", "QkJC"),
        ];
        let blobs = |h: &str, p| allowed_blobs(&lines, h, p);
        assert_eq!(blobs("app.example.com", 22).len(), 1);
        assert_eq!(blobs("APP.example.com", 22).len(), 1);
        assert_eq!(blobs("10.0.0.5", 22).len(), 1);
        assert_eq!(blobs("app.example.com", 2222).len(), 1);
        assert_eq!(blobs("app.example.com", 2223).len(), 0);
        assert_eq!(blobs("example.com", 22).len(), 0);
        assert_eq!(blobs("evil-app.example.com", 22).len(), 0);

        let salt = b"0123456789abcdefghij";
        let mut mac = Hmac::<Sha1>::new_from_slice(salt).unwrap();
        mac.update(b"[hashed.example]:2200");
        let hash = mac.finalize().into_bytes();
        let hashed = format!(
            "|1|{}|{} ssh-ed25519 QUFB",
            data_encoding::BASE64.encode(salt),
            data_encoding::BASE64.encode(&hash)
        );
        assert_eq!(
            allowed_blobs(std::slice::from_ref(&hashed), "hashed.example", 2200).len(),
            1
        );
        assert_eq!(
            allowed_blobs(std::slice::from_ref(&hashed), "hashed.example", 22).len(),
            0
        );
        assert_eq!(allowed_blobs(&[hashed], "other.example", 2200).len(), 0);
    }

    #[test]
    fn status_lines_parse_into_the_fixed_vocabulary() {
        assert_eq!(parse_status(b"storm:created\n"), Ok(Outcome::Created));
        assert_eq!(
            parse_status(b"noise\nstorm:unchanged\n"),
            Ok(Outcome::Unchanged)
        );
        assert_eq!(
            parse_status(b"storm:placed /srv/.env.storm-bak-20260101T000000Z\n"),
            Ok(Outcome::Replaced {
                backup: "/srv/.env.storm-bak-20260101T000000Z".into()
            })
        );
        assert_eq!(parse_status(b"storm:error no_dir\n"), Err("no_dir"));
        assert_eq!(
            parse_status(b"storm:error whatever the remote says\n"),
            Err("unknown")
        );
        assert_eq!(parse_status(b""), Err("no_status"));
    }

    #[test]
    fn read_back_wants_exactly_one_matching_line() {
        assert!(verified(b"A=1\nB=x y\nC=3\n", "B", b"x y"));
        assert!(verified(b"export B=x\n", "B", b"x"));
        assert!(!verified(b"B=x\nB=x\n", "B", b"x"));
        assert!(!verified(b"B=y\n", "B", b"x"));
        assert!(!verified(b"A=1\n", "B", b"x"));
        assert!(!verified(b"BB=x\n", "B", b"x"));
        assert!(!verified(b"B=xx\n", "B", b"x"));
    }

    #[test]
    fn the_script_creates_a_file_with_mode_600() {
        let dir = tempdir::TempDir::new("storm-place").unwrap();
        let file = dir.path().join("app.env");
        assert_eq!(place_file(&file, "TOKEN", None, "abc"), "storm:created\n");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "TOKEN=abc\n");
        assert_eq!(mode_of(&file), 0o600);
        assert!(backups(dir.path()).is_empty());
        let names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(names.len(), 1, "no temp file is left behind");
    }

    #[test]
    fn the_script_replaces_one_line_backs_up_and_keeps_the_mode() {
        let dir = tempdir::TempDir::new("storm-place").unwrap();
        let file = dir.path().join("app.env");
        std::fs::write(&file, "# keep\nA=1\nTOKEN=old\nexport TOKEN=older\nB=2").unwrap();
        std::fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(0o640))
            .unwrap();
        let out = place_file(&file, "TOKEN", None, "new");
        let bak = backups(dir.path());
        assert_eq!(bak.len(), 1);
        assert_eq!(out, format!("storm:placed {}\n", bak[0].display()));
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "# keep\nA=1\nB=2\nTOKEN=new\n"
        );
        assert_eq!(mode_of(&file), 0o640);
        assert_eq!(mode_of(&bak[0]), 0o640);
        assert_eq!(
            std::fs::read_to_string(&bak[0]).unwrap(),
            "# keep\nA=1\nTOKEN=old\nexport TOKEN=older\nB=2"
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn the_script_sets_the_mode_when_asked() {
        let dir = tempdir::TempDir::new("storm-place").unwrap();
        let file = dir.path().join("app.env");
        place_file(&file, "A", Some("640"), "1");
        assert_eq!(mode_of(&file), 0o640);
        place_file(&file, "B", Some("600"), "2");
        assert_eq!(mode_of(&file), 0o600);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "A=1\nB=2\n");
    }

    #[test]
    fn an_identical_line_changes_nothing_and_makes_no_backup() {
        let dir = tempdir::TempDir::new("storm-place").unwrap();
        let file = dir.path().join("app.env");
        std::fs::write(&file, "A=1\nTOKEN=same\n").unwrap();
        assert_eq!(
            place_file(&file, "TOKEN", None, "same"),
            "storm:unchanged\n"
        );
        assert!(backups(dir.path()).is_empty());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "A=1\nTOKEN=same\n");
        std::fs::write(&file, "export TOKEN=same\n").unwrap();
        assert!(place_file(&file, "TOKEN", None, "same").starts_with("storm:placed "));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "TOKEN=same\n");
        std::fs::write(&file, "TOKEN=same\nTOKEN=other\n").unwrap();
        assert!(place_file(&file, "TOKEN", None, "same").starts_with("storm:placed "));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "TOKEN=same\n");
    }

    #[test]
    fn the_script_refuses_symlinks_directories_and_missing_dirs() {
        let dir = tempdir::TempDir::new("storm-place").unwrap();
        let real = dir.path().join("real.env");
        std::fs::write(&real, "A=1\n").unwrap();
        let link = dir.path().join("link.env");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(place_file(&link, "A", None, "2"), "storm:error symlink\n");
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "A=1\n");
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        assert_eq!(
            place_file(&sub, "A", None, "2"),
            "storm:error not_regular\n"
        );
        let missing = dir.path().join("nodir").join("x.env");
        assert_eq!(place_file(&missing, "A", None, "2"), "storm:error no_dir\n");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 3);
    }

    #[test]
    fn the_script_rejects_malformed_input_and_short_values() {
        let dir = tempdir::TempDir::new("storm-place").unwrap();
        let file = dir.path().join("a.env");
        let p = file.to_str().unwrap();
        for input in [
            format!("{p}\nA B\n-\n1\nx"),
            format!("{p}\n1A\n-\n1\nx"),
            format!("{p}\nA\n999\n1\nx"),
            format!("{p}\nA\n-\nx\nx"),
            "rel\nA\n-\n1\nx".to_string(),
        ] {
            assert_eq!(
                run_script(input.as_bytes()).1,
                "storm:error bad_input\n",
                "{input}"
            );
        }
        assert_eq!(
            run_script(format!("{p}\nA\n-\n10\nabc").as_bytes()).1,
            "storm:error short_input\n"
        );
        assert!(!file.exists());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_value_is_never_expanded_or_executed_by_the_remote_shell() {
        let dir = tempdir::TempDir::new("storm-place").unwrap();
        let file = dir.path().join("a.env");
        let canary = dir.path().join("pwned");
        let values = [
            format!("$(touch {})", canary.display()),
            format!("`touch {}`", canary.display()),
            "a b  =c $HOME ${HOME} \\n \\\\ * ? [x] ~ & | ; > < ( )".to_string(),
            "'; touch pwned; '".to_string(),
            "\"quoted\" 'single' %s %d".to_string(),
            "  spaces kept  ".to_string(),
        ];
        for (i, value) in values.iter().enumerate() {
            let var = format!("V{i}");
            let line = quote(value, Quote::None).map(|b| b.to_vec());
            let rest = match line {
                Ok(b) => b,
                Err(_) => quote(value, Quote::Double).unwrap().to_vec(),
            };
            let out = place_file(&file, &var, None, std::str::from_utf8(&rest).unwrap());
            assert!(out.starts_with("storm:"), "{out}");
            let text = std::fs::read(&file).unwrap();
            assert!(verified(&text, &var, &rest), "{value}");
        }
        assert!(!canary.exists());
        assert!(!dir.path().join("pwned").exists());
    }
}
