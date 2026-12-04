//! Decision 165-5: the server writes one `VAR=value` line into an env file on
//! a remote machine over ssh, with a credential the person allowed for that
//! host. The value goes server -> remote on the ssh channel's stdin and
//! nowhere else: not argv, not the command string, not a log. The remote side
//! is one fixed POSIX `sh` script that takes its inputs from stdin.

#![cfg_attr(not(unix), allow(dead_code))]

#[cfg(unix)]
use std::sync::atomic::Ordering;
use std::time::Duration;

use hmac::{Hmac, Mac};
use sha1::Sha1;
#[cfg(unix)]
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use zeroize::Zeroizing;

#[cfg(unix)]
use super::ssh_place_agent::Agent;

pub const TOTAL_TIMEOUT: Duration = Duration::from_secs(40);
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

/// The `allowed_hosts` lines that name this host and port. A non-default
/// port is written `[host]:port`, as in `known_hosts`.
pub fn allowed_lines(allowed_hosts: &[String], host: &str, port: u16) -> Vec<String> {
    let wanted = host_string(&host.to_ascii_lowercase(), port);
    allowed_hosts
        .iter()
        .filter(|line| {
            let mut parts = line.split_whitespace();
            let (Some(patterns), Some(_), Some(_)) = (parts.next(), parts.next(), parts.next())
            else {
                return false;
            };
            patterns.split(',').any(|p| pattern_names(p, &wanted))
        })
        .cloned()
        .collect()
}

// ---- the remote script -------------------------------------------------------

/// Reads `path`, `var`, `mode` (`-` keeps the file's own) and the value's
/// byte length, one per line, then the value, from stdin. No single quotes:
/// the whole text is the one quoted argument of `sh -c`.
const SCRIPT: &str = r#"LC_ALL=C
export LC_ALL
umask 077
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
  [ -O "$path" ] || [ "$(id -u)" = 0 ] || fail owner_mismatch
  existed=1
fi
line=$(mktemp "$dir/.storm-line-XXXXXX") || fail temp_failed
tmp=$(mktemp "$dir/.storm-new-XXXXXX") || { rm -f "$line"; fail temp_failed; }
trap "rm -f \"\$line\" \"\$tmp\"" EXIT
trap "exit 1" HUP INT TERM
{ printf "%s=" "$var"; head -c "$len"; printf "\n"; } > "$line" || fail write_failed
got=$(wc -c < "$line")
set -- $got
[ "$1" -eq $((len + ${#var} + 2)) ] || fail short_input
finish() {
  result=$2
  if [ -n "$existed" ] && [ "$mode" = "-" ]; then
    perms=$(ls -ld -- "$path")
    set -- $perms
    case $1 in
      ????r*|???????r*)
        m=$(stat -c %a -- "$path" 2>/dev/null || stat -f %Lp -- "$path" 2>/dev/null)
        echo "storm:warn ${m:-$1}";;
    esac
  fi
  echo "storm:$result"
  echo "storm:readback"
  head -c 1048577 -- "$path"
  exit 0
}
if [ -n "$existed" ]; then
  if grep -a -E -e "^(export[[:space:]]+)?${var}=" -- "$path" | cmp -s - "$line"; then
    finish x unchanged
  fi
  tr -d "\\000" < "$path" | cmp -s - "$path" || fail binary_file
  bak=$(mktemp "$path.storm-bak-$(date -u +%Y%m%dT%H%M%SZ)-XXXXXX") || fail backup_failed
  cp -p -- "$path" "$bak" || { rm -f "$bak"; fail backup_failed; }
  cp -p -- "$path" "$tmp" || fail write_failed
  chmod u+rw "$tmp" 2>/dev/null
  awk -v pat="^(export[[:space:]]+)?${var}=" "FNR == NR { nl = \$0; next } \$0 ~ pat { if (!done) { print nl; done = 1 } next } { print } END { if (!done) print nl }" "$line" "$path" > "$tmp" || fail write_failed
else
  cat -- "$line" > "$tmp" || fail write_failed
fi
if [ "$mode" != "-" ]; then chmod "$mode" "$tmp" || fail chmod_failed; fi
mv -f -- "$tmp" "$path" || fail move_failed
if [ -n "$existed" ]; then finish x "placed $bak"; else finish x created; fi
"#;

fn command() -> String {
    format!("sh -c '{SCRIPT}'")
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
    "owner_mismatch",
    "temp_failed",
    "write_failed",
    "short_input",
    "binary_file",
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

pub const MARKER: &[u8] = b"storm:readback\n";

/// The status lines the script printed before the file's own bytes: the
/// outcome and an optional mode warning.
pub fn parse_status(header: &[u8]) -> Result<(Outcome, Option<String>), &'static str> {
    let text = String::from_utf8_lossy(header);
    let mut warning = None;
    let mut outcome = None;
    for line in text.lines().filter_map(|l| l.strip_prefix("storm:")) {
        match line.split_once(' ') {
            None if line == "created" => outcome = Some(Outcome::Created),
            None if line == "unchanged" => outcome = Some(Outcome::Unchanged),
            Some(("placed", backup)) => {
                outcome = Some(Outcome::Replaced {
                    backup: backup
                        .chars()
                        .filter(|c| !c.is_control())
                        .take(MAX_PATH + 64)
                        .collect(),
                })
            }
            Some(("warn", mode)) => {
                let mode: String = mode
                    .chars()
                    .filter(|c| c.is_ascii_graphic())
                    .take(16)
                    .collect();
                warning = Some(format!("file is readable by group/others (mode {mode})"));
            }
            Some(("error", reason)) => return Err(remote_reason(reason.trim())),
            _ => {}
        }
    }
    outcome.map(|o| (o, warning)).ok_or("no_status")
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

// ---- the ssh client ----------------------------------------------------------

pub struct Done {
    pub outcome: Outcome,
    /// False when the file was too large to read back and compare.
    pub verified: bool,
    pub warning: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaceError {
    ClientMissing,
    ConnectFailed,
    HostKeyNotAllowed,
    AuthFailed,
    /// The script refused or failed with nothing changed.
    Remote(&'static str),
    /// The script wrote the file and the read-back disagrees.
    VerifyMismatch(&'static str),
    /// The login succeeded and then the answer never came: the file may or
    /// may not have been written.
    Unknown,
}

#[cfg(not(unix))]
pub fn find_ssh() -> Option<std::path::PathBuf> {
    None
}

/// `ssh` from the server's own `PATH`, else the usual places.
#[cfg(unix)]
pub fn find_ssh() -> Option<std::path::PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain(["/usr/bin", "/bin", "/usr/local/bin"].map(std::path::PathBuf::from))
        .map(|d| d.join("ssh"))
        .find(|p| {
            p.metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
}

/// The host key types of known_hosts lines, as `HostKeyAlgorithms` names:
/// never `ssh-rsa` (SHA-1), and no certificates.
fn host_key_algorithms(lines: &[String]) -> String {
    let mut out: Vec<&str> = Vec::new();
    for line in lines {
        let names: &[&str] = match line.split_whitespace().nth(1) {
            Some("ssh-rsa") => &["rsa-sha2-512", "rsa-sha2-256"],
            Some("ssh-ed25519") => &["ssh-ed25519"],
            Some("ecdsa-sha2-nistp256") => &["ecdsa-sha2-nistp256"],
            Some("ecdsa-sha2-nistp384") => &["ecdsa-sha2-nistp384"],
            Some("ecdsa-sha2-nistp521") => &["ecdsa-sha2-nistp521"],
            _ => &[],
        };
        for n in names {
            if !out.contains(n) {
                out.push(n);
            }
        }
    }
    out.join(",")
}

/// A 0700 directory removed on drop: the agent socket, the known_hosts file
/// and the public key live here for one ssh process.
#[cfg(unix)]
struct Scratch(std::path::PathBuf);

#[cfg(unix)]
impl Scratch {
    fn new() -> std::io::Result<Self> {
        use std::os::unix::fs::DirBuilderExt;
        let dir =
            std::env::temp_dir().join(format!("storm-place-{}", uuid::Uuid::new_v4().simple()));
        std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
        Ok(Self(dir))
    }
}

#[cfg(unix)]
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(unix)]
fn private_file(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?
        .write_all(text.as_bytes())
}

/// The arguments of the one ssh invocation. Nothing here is user data but the
/// user, port and host, each validated, and the host after `--`.
fn ssh_args(target: &Target, dir: &std::path::Path, algorithms: &str) -> Vec<String> {
    let d = |name: &str| dir.join(name).display().to_string();
    let mut a: Vec<String> = Vec::new();
    for o in ["-F".to_string(), "/dev/null".to_string()] {
        a.push(o);
    }
    for o in [
        "BatchMode=yes".to_string(),
        "StrictHostKeyChecking=yes".to_string(),
        format!("UserKnownHostsFile={}", d("known_hosts")),
        "GlobalKnownHostsFile=/dev/null".to_string(),
        format!("IdentityAgent={}", d("agent.sock")),
        "IdentitiesOnly=yes".to_string(),
        format!("IdentityFile={}", d("key.pub")),
        "PreferredAuthentications=publickey".to_string(),
        "ForwardAgent=no".to_string(),
        "ClearAllForwardings=yes".to_string(),
        "UpdateHostKeys=no".to_string(),
        "ProxyCommand=none".to_string(),
        "ProxyJump=none".to_string(),
        "PermitLocalCommand=no".to_string(),
        "ControlMaster=no".to_string(),
        "ControlPath=none".to_string(),
        "CheckHostIP=no".to_string(),
        "LogLevel=INFO".to_string(),
        format!("HostKeyAlgorithms={algorithms}"),
        "ConnectTimeout=10".to_string(),
    ] {
        a.push("-o".into());
        a.push(o);
    }
    a.extend([
        "-l".to_string(),
        target.user.clone(),
        "-p".to_string(),
        target.port.to_string(),
        "--".to_string(),
        target.host.clone(),
        command(),
    ]);
    a
}

fn classify(stderr: &[u8]) -> Option<PlaceError> {
    let text = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    if text.contains("host key verification failed")
        || text.contains("remote host identification has changed")
        || text.contains("no matching host key type")
    {
        Some(PlaceError::HostKeyNotAllowed)
    } else if text.contains("permission denied") {
        Some(PlaceError::AuthFailed)
    } else {
        None
    }
}

fn find_marker(out: &[u8]) -> Option<usize> {
    let mut at = 0;
    while let Some(i) = out[at..]
        .windows(MARKER.len())
        .position(|w| w == MARKER)
        .map(|i| i + at)
    {
        if i == 0 || out[i - 1] == b'\n' {
            return Some(i);
        }
        at = i + 1;
    }
    None
}

/// Runs the system `ssh` to the target, logging in with the chosen key
/// through a one-shot agent that signs only for the host key `lines` name,
/// writes the line and reads the file back. `rest` is what follows `VAR=`.
#[cfg(unix)]
pub async fn place(
    target: &Target,
    lines: &[String],
    public_line: &str,
    pem: &str,
    var: &str,
    mode: Option<&str>,
    rest: &[u8],
) -> Result<Done, PlaceError> {
    let ssh = find_ssh().ok_or(PlaceError::ClientMissing)?;
    let scratch = Scratch::new().map_err(|_| PlaceError::ConnectFailed)?;
    let dir = &scratch.0;
    private_file(&dir.join("known_hosts"), &(lines.join("\n") + "\n"))
        .and_then(|()| private_file(&dir.join("key.pub"), &format!("{public_line}\n")))
        .map_err(|_| PlaceError::ConnectFailed)?;
    let agent = Agent::start(&dir.join("agent.sock"), dir, pem, public_line, lines)
        .map_err(|_| PlaceError::ConnectFailed)?;
    let mut child = tokio::process::Command::new(ssh)
        .args(ssh_args(target, dir, &host_key_algorithms(lines)))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", dir)
        .env("LANG", "C")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| PlaceError::ClientMissing)?;
    let input = frame(&target.path, var, mode, rest);
    let (mut stdin, mut stdout, mut stderr) = (
        child.stdin.take().ok_or(PlaceError::ConnectFailed)?,
        child.stdout.take().ok_or(PlaceError::ConnectFailed)?,
        child.stderr.take().ok_or(PlaceError::ConnectFailed)?,
    );
    let run = async {
        let write = async {
            let _ = stdin.write_all(&input).await;
            drop(stdin);
        };
        let read_out = async {
            let mut out = Zeroizing::new(Vec::new());
            let _ = (&mut stdout)
                .take((MAX_READBACK + 16 * 1024) as u64)
                .read_to_end(&mut out)
                .await;
            out
        };
        let read_err = async {
            let mut err = Vec::new();
            let _ = (&mut stderr).take(16 * 1024).read_to_end(&mut err).await;
            err
        };
        let ((), out, err) = tokio::join!(write, read_out, read_err);
        let _ = child.wait().await;
        (out, err)
    };
    let ran = tokio::time::timeout(TOTAL_TIMEOUT, run).await;
    let signed = agent.signed.load(Ordering::SeqCst);
    drop(agent);
    let Ok((out, err)) = ran else {
        return Err(if signed {
            PlaceError::Unknown
        } else {
            PlaceError::ConnectFailed
        });
    };
    let split = find_marker(&out);
    let header = &out[..split.unwrap_or(out.len())];
    match parse_status(header) {
        Err("no_status") => Err(classify(&err).unwrap_or(if signed {
            PlaceError::Unknown
        } else {
            PlaceError::ConnectFailed
        })),
        Err(reason) => Err(PlaceError::Remote(reason)),
        Ok((outcome, warning)) => {
            let content = split.map(|i| &out[i + MARKER.len()..]);
            let verified_ok = match content {
                Some(c) if c.len() <= MAX_READBACK => Some(verified(c, var, rest)),
                _ => None,
            };
            match verified_ok {
                Some(false) => Err(PlaceError::VerifyMismatch("verify_mismatch")),
                other => Ok(Done {
                    outcome,
                    verified: other.is_some(),
                    warning,
                }),
            }
        }
    }
}

#[cfg(not(unix))]
pub async fn place(
    _: &Target,
    _: &[String],
    _: &str,
    _: &str,
    _: &str,
    _: Option<&str>,
    _: &[u8],
) -> Result<Done, PlaceError> {
    Err(PlaceError::ClientMissing)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    /// Shells the script is run under: the box's `sh`, plus dash and
    /// busybox's ash where they exist.
    fn shells() -> Vec<Vec<&'static str>> {
        let have = |name: &str| {
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
                .any(|d| d.join(name).is_file())
        };
        let mut out = vec![vec!["sh"]];
        if have("dash") {
            out.push(vec!["dash"]);
        }
        if have("busybox") {
            out.push(vec!["busybox", "ash"]);
        }
        out
    }

    fn run_script(input: &[u8]) -> (i32, String) {
        run_script_in(&["sh"], input)
    }

    fn run_script_in(shell: &[&str], input: &[u8]) -> (i32, String) {
        use std::io::Write;
        let mut child = Command::new(shell[0])
            .args(&shell[1..])
            .arg("-c")
            .arg(SCRIPT)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        let out = child.wait_with_output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let header = text.split("storm:readback\n").next().unwrap().to_string();
        (out.status.code().unwrap(), header)
    }

    fn place_raw(path: &std::path::Path, var: &str, mode: Option<&str>, rest: &str) -> String {
        let (_, out) = run_script(&frame(path.to_str().unwrap(), var, mode, rest.as_bytes()));
        out
    }

    /// The status without the mode warning, which these tests' default-mode
    /// files would all raise.
    fn place_file(path: &std::path::Path, var: &str, mode: Option<&str>, rest: &str) -> String {
        strip_warning(&place_raw(path, var, mode, rest))
    }

    fn strip_warning(out: &str) -> String {
        out.lines()
            .filter(|l| !l.starts_with("storm:warn"))
            .map(|l| format!("{l}\n"))
            .collect()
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
        let c = command();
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
        let blobs = |h: &str, p| allowed_lines(&lines, h, p);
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
            allowed_lines(std::slice::from_ref(&hashed), "hashed.example", 2200).len(),
            1
        );
        assert_eq!(
            allowed_lines(std::slice::from_ref(&hashed), "hashed.example", 22).len(),
            0
        );
        assert_eq!(allowed_lines(&[hashed], "other.example", 2200).len(), 0);
    }

    #[test]
    fn status_lines_parse_into_the_fixed_vocabulary() {
        let got = |s: &[u8]| parse_status(s);
        assert_eq!(got(b"storm:created\n"), Ok((Outcome::Created, None)));
        assert_eq!(
            got(b"noise\nstorm:unchanged\n"),
            Ok((Outcome::Unchanged, None))
        );
        assert_eq!(
            got(b"storm:warn 644\nstorm:placed /srv/.env.storm-bak-1-abc\n"),
            Ok((
                Outcome::Replaced {
                    backup: "/srv/.env.storm-bak-1-abc".into()
                },
                Some("file is readable by group/others (mode 644)".into())
            ))
        );
        assert_eq!(got(b"storm:error no_dir\n"), Err("no_dir"));
        assert_eq!(got(b"storm:error owner_mismatch\n"), Err("owner_mismatch"));
        assert_eq!(
            got(b"storm:error whatever the remote says\n"),
            Err("unknown")
        );
        assert_eq!(got(b""), Err("no_status"));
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
            "# keep\nA=1\nTOKEN=new\nB=2\n"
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
    fn bytes_that_are_not_text_survive_a_replacement() {
        let dir = tempdir::TempDir::new("storm-place").unwrap();
        let file = dir.path().join("app.env");
        let original = b"LATIN=caf\xe9\nTOKEN=old\nTAIL=\xff\xfe\n".to_vec();
        std::fs::write(&file, &original).unwrap();
        assert!(place_file(&file, "TOKEN", None, "new").starts_with("storm:placed "));
        assert_eq!(
            std::fs::read(&file).unwrap(),
            b"LATIN=caf\xe9\nTOKEN=new\nTAIL=\xff\xfe\n"
        );
        assert_eq!(place_file(&file, "TOKEN", None, "new"), "storm:unchanged\n");
    }

    #[test]
    fn a_file_holding_a_nul_is_refused_untouched() {
        let dir = tempdir::TempDir::new("storm-place").unwrap();
        let file = dir.path().join("app.env");
        std::fs::write(&file, b"NUL=a\0b\nTOKEN=old\n").unwrap();
        assert_eq!(
            place_file(&file, "TOKEN", None, "new"),
            "storm:error binary_file\n"
        );
        assert_eq!(std::fs::read(&file).unwrap(), b"NUL=a\0b\nTOKEN=old\n");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_world_readable_file_is_placed_with_a_warning_unless_a_mode_is_set() {
        let dir = tempdir::TempDir::new("storm-place").unwrap();
        let file = dir.path().join("app.env");
        std::fs::write(&file, "A=1\n").unwrap();
        std::fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(0o644))
            .unwrap();
        let out = place_raw(&file, "B", None, "2");
        assert!(out.starts_with("storm:warn 644\nstorm:placed "), "{out}");
        assert_eq!(mode_of(&file), 0o644);
        let out = place_file(&file, "C", Some("600"), "3");
        assert!(!out.contains("warn"), "{out}");
        assert_eq!(mode_of(&file), 0o600);
        std::fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .unwrap();
        assert!(!place_raw(&file, "D", None, "4").contains("warn"));
    }

    #[test]
    fn the_script_gives_the_same_result_under_every_shell_here() {
        for shell in shells() {
            let dir = tempdir::TempDir::new("storm-place").unwrap();
            let file = dir.path().join("app.env");
            std::fs::write(&file, "A=1\nTOKEN=old\nexport TOKEN=dup\nB=2\n").unwrap();
            let input = frame(file.to_str().unwrap(), "TOKEN", None, b"it is $HOME `x`");
            let (_, out) = run_script_in(&shell, &input);
            let out = strip_warning(&out);
            assert!(out.starts_with("storm:placed "), "{shell:?} {out}");
            assert_eq!(
                std::fs::read_to_string(&file).unwrap(),
                "A=1\nTOKEN=it is $HOME `x`\nB=2\n",
                "{shell:?}"
            );
            let (_, out) = run_script_in(&shell, &input);
            assert_eq!(strip_warning(&out), "storm:unchanged\n", "{shell:?}");
            let fresh = dir.path().join("fresh.env");
            let input = frame(fresh.to_str().unwrap(), "A", None, b"1");
            assert_eq!(
                run_script_in(&shell, &input).1,
                "storm:created\n",
                "{shell:?}"
            );
        }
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
