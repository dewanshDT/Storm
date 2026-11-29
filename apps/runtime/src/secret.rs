//! Decision 165-4: `storm-runtime secret run | place --pipe | generate`.
//!
//! The agent's process asks the host daemon on its own socket (the session's
//! handle, the connector checked by `peer_identity`); the host pulls the
//! value from the server on the host token, registers it for output
//! redaction, and returns it on that local socket. The CLI process then
//! execs the command with the value in its environment (`run`) or on its
//! stdin (`place --pipe`). A value is never in argv, a file or a log: it is
//! a [`SecretOsString`] from the socket to the child.

use std::ffi::OsString;
use std::io::Write;
use std::time::Duration;

use clap::{Subcommand, ValueEnum};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::credential::{SecretOsString, wipe};

/// What the host advertises in `credentials` for this feature.
pub const CAPABILITY: &str = "secret";

/// The session's own handle for this command, set in every session's env.
pub const HANDLE_ENV: &str = "STORM_SESSION_HANDLE";

const PULL_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_ANSWER: usize = 4 * 1024 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(30);
/// The server connects, writes and reads back: up to its own 40 s.
const PLACE_TIMEOUT: Duration = Duration::from_secs(60);
/// How many pulls of one request run at once.
const PULL_PARALLEL: usize = 4;
const MAX_NAMES: usize = 64;

/// Codes the server's routes answer with; a `404` without one is an old
/// server that has no such route.
const SERVER_CODES: &[&str] = &[
    "not_in_scope",
    "wrong_kind",
    "needs_value",
    "not_your_session",
    "session_not_running",
    "no_workspace",
    "name_taken",
    "bad_name",
    "bad_value",
    "bad_request_body",
    "identity_unverified",
    "set_partly_out_of_scope",
    "generate_limit",
    "no_ssh_credential",
    "ssh_client_missing",
    "host_key_not_allowed",
    "connect_failed",
    "auth_failed",
    "remote_failed",
    "value_unquotable",
    "bad_target",
    "bad_var",
    "bad_mode",
    "bad_quote",
    "rate_limited",
    "internal",
];

pub const IDENTITY_TEXT: &str = "this host cannot prove who connects to it, so it serves only secrets scoped to all hosts or to this host: widen the scope in Settings";

pub const UNSUPPORTED: &str = "unsupported";
pub const UNSUPPORTED_TEXT: &str = "this Storm server doesn't support credentials; update it";

/// The `credentials` kinds this host advertises. Nowhere to hand a value to
/// a command on Windows, so none there.
pub fn capabilities() -> Vec<&'static str> {
    if cfg!(unix) {
        vec![CAPABILITY]
    } else {
        Vec::new()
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

// ---- the CLI ---------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Charset {
    Alnum,
    Hex,
    Base64url,
}

impl Charset {
    fn as_str(self) -> &'static str {
        match self {
            Self::Alnum => "alnum",
            Self::Hex => "hex",
            Self::Base64url => "base64url",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum QuoteMode {
    None,
    Single,
    Double,
}

impl QuoteMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Single => "single",
            Self::Double => "double",
        }
    }
}

/// Where `place --ssh` writes.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct Target {
    pub user: String,
    pub host: String,
    pub port: u16,
    pub path: String,
}

pub fn valid_var(s: &str) -> bool {
    let b = s.as_bytes();
    (1..=128).contains(&b.len())
        && (b[0].is_ascii_alphabetic() || b[0] == b'_')
        && b.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_')
}

fn valid_user(s: &str) -> bool {
    let b = s.as_bytes();
    (1..=32).contains(&b.len())
        && (b[0].is_ascii_alphanumeric() || b[0] == b'_')
        && b.iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'-'))
}

fn valid_host(s: &str) -> bool {
    if s.is_empty() || s.len() > 253 || s.starts_with(['-', '.']) {
        return false;
    }
    if s.contains(':') {
        return s.parse::<std::net::Ipv6Addr>().is_ok();
    }
    s.bytes()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_'))
}

fn valid_path(s: &str) -> bool {
    s.starts_with('/')
        && s.len() > 1
        && s.len() <= 4096
        && !s.ends_with('/')
        && !s.chars().any(|c| c == '\0' || c == '\n' || c == '\r')
}

/// `USER@HOST[:PORT]:/abs/path`, with an IPv6 host in brackets.
pub fn parse_target(text: &str) -> Option<Target> {
    let (user, rest) = text.split_once('@')?;
    let (host, rest) = match rest.strip_prefix('[') {
        Some(bracketed) => {
            let (host, after) = bracketed.split_once(']')?;
            host.parse::<std::net::Ipv6Addr>().ok()?;
            (host, after.strip_prefix(':')?)
        }
        None => rest.split_once(':')?,
    };
    let (port, path) = match rest.split_once(':') {
        Some((port, path)) if !port.is_empty() && port.bytes().all(|c| c.is_ascii_digit()) => {
            (port.parse::<u16>().ok().filter(|p| *p != 0)?, path)
        }
        _ => (22, rest),
    };
    (valid_user(user) && valid_host(host) && valid_path(path)).then(|| Target {
        user: user.into(),
        host: host.into(),
        port,
        path: path.into(),
    })
}

/// Three octal digits, with an optional leading 0.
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

pub const ABOUT: &str = "Use the user's secrets without seeing them";
pub const LONG_ABOUT: &str = "Use the user's secrets without seeing them.\n\n\
A secret's value is never printed: not by these commands, not in their errors. \
The `list_credentials` tool lists which secrets exist for this session. A value \
the host handed to a command is redacted from this session's terminal output \
if the command echoes it (also base64 and URL-encoded); values shorter than 8 \
bytes are not redacted. Not covered: MIME-wrapped base64, a value split by a \
full-screen program's cursor movement, and any other transformation of it.";

/// `storm-runtime secret …`.
#[derive(Debug, clap::Args)]
pub struct Args {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Run a command with secrets in its environment, as NAME=value (a set's
    /// members by their own names). Exits with the command's status; when a
    /// secret is missing or out of scope, prints why, runs nothing and
    /// exits 2.
    ///
    /// storm-runtime secret run API_KEY DB_PASSWORD -- ./deploy.sh
    /// storm-runtime secret run --set staging -- ./deploy.sh
    Run {
        /// A set of secrets to pass, instead of names.
        #[arg(long, conflicts_with = "names")]
        set: Option<String>,
        /// The secrets to pass, each as an environment variable of its name.
        #[arg(required_unless_present = "set")]
        names: Vec<String>,
        /// The command and its arguments, after `--`.
        #[arg(last = true, required = true, allow_hyphen_values = true)]
        command: Vec<OsString>,
    },
    /// Hand one secret on: to a command's standard input (`--pipe`), or into
    /// an env file on another machine (`--ssh`), which Storm's server writes
    /// over ssh so the value never reaches this host. Nothing prints it.
    ///
    /// storm-runtime secret place TOKEN --pipe -- some-tool login --stdin
    /// storm-runtime secret place TOKEN --ssh deploy@app.example.com:/srv/app/.env --as APP_TOKEN
    Place {
        name: String,
        /// Pass the value on the command's standard input.
        #[arg(long, required_unless_present = "ssh", conflicts_with = "ssh")]
        pipe: bool,
        /// End the piped value with a newline.
        #[arg(long, requires = "pipe")]
        newline: bool,
        /// Write it into this file: [USER@]HOST[:PORT]:/absolute/path. The
        /// user is required, and the host must be listed in the allowed
        /// hosts of an ssh credential in scope.
        #[arg(long, requires = "var")]
        ssh: Option<String>,
        /// The variable to set, as `VAR=value` in that file.
        #[arg(long = "as", requires = "ssh")]
        var: Option<String>,
        /// The file's mode (octal, such as 600). Default: keep its own, else 600.
        #[arg(long, requires = "ssh")]
        mode: Option<String>,
        /// The ssh credential to use (default: the first in scope that lists the host).
        #[arg(long, requires = "ssh")]
        with: Option<String>,
        /// How the value is written after `VAR=`.
        #[arg(long, value_enum, default_value = "none", requires = "ssh")]
        quote: QuoteMode,
        #[arg(
            last = true,
            required_unless_present = "ssh",
            conflicts_with = "ssh",
            allow_hyphen_values = true
        )]
        command: Vec<OsString>,
    },
    /// Make a new random secret scoped to this session's workspace. Prints
    /// only its name and fingerprint, never the value; it exists only for
    /// `secret run` and `place`. Refuses a name that is taken.
    Generate {
        name: String,
        /// 16 to 128 characters (default 32).
        #[arg(long)]
        length: Option<u32>,
        #[arg(long, value_enum)]
        charset: Option<Charset>,
        #[arg(long)]
        description: Option<String>,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub struct Failure {
    pub code: String,
    pub name: Option<String>,
    pub message: String,
}

impl Failure {
    fn local(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            name: None,
            message: message.into(),
        }
    }

    fn report(&self) {
        let subject = self
            .name
            .as_deref()
            .map(|n| format!("{n}: "))
            .unwrap_or_default();
        eprintln!(
            "storm-runtime secret: {subject}{} ({})",
            self.message, self.code
        );
    }
}

/// The exit status of the CLI itself, when it could not run anything.
const REFUSED: i32 = 2;

pub fn run(args: Args) -> i32 {
    match execute(args.command) {
        Ok(code) => code,
        Err(failure) => {
            failure.report();
            REFUSED
        }
    }
}

fn execute(command: Command) -> Result<i32, Failure> {
    if cfg!(not(unix)) && !matches!(command, Command::Generate { .. }) {
        return Err(Failure::local(
            "unsupported_platform",
            "secrets are not available on Windows",
        ));
    }
    match command {
        Command::Run {
            set,
            names,
            command,
        } => {
            let op = match set {
                Some(set) if valid_set_name(&set) => Op::GetSet { set },
                Some(_) => return Err(Failure::local("bad_name", "not a set name")),
                None => {
                    let mut names = names;
                    names.dedup();
                    check_names(&names)?;
                    Op::Get { names }
                }
            };
            let values = match request(op)? {
                Answer::Values { values } => values,
                _ => {
                    return Err(Failure::local(
                        "bad_answer",
                        "unexpected answer from the host",
                    ));
                }
            };
            exec_with_env(command, values)
        }
        Command::Place {
            name,
            ssh: Some(ssh),
            var,
            mode,
            with,
            quote,
            ..
        } => {
            check_names(std::slice::from_ref(&name))?;
            let bad = |what: &str| Failure {
                code: "bad_target".into(),
                name: None,
                message: what.into(),
            };
            let target = parse_target(&ssh).ok_or_else(|| {
                bad("expected USER@HOST[:PORT]:/absolute/path (the user is required)")
            })?;
            let var = var
                .filter(|v| valid_var(v))
                .ok_or_else(|| Failure::local("bad_var", "--as takes a name like APP_TOKEN"))?;
            let mode = match mode {
                Some(m) => Some(normalise_mode(&m).ok_or_else(|| {
                    Failure::local("bad_mode", "--mode takes octal digits, such as 600")
                })?),
                None => None,
            };
            if let Some(with) = &with
                && !valid_name(with)
            {
                return Err(Failure {
                    code: "bad_name".into(),
                    name: Some(
                        with.chars()
                            .filter(char::is_ascii_graphic)
                            .take(64)
                            .collect(),
                    ),
                    message: "names are upper case letters, digits and _".into(),
                });
            }
            let op = Op::Place {
                name: name.clone(),
                target: target.clone(),
                var: var.clone(),
                mode,
                with,
                quote: quote.as_str().to_string(),
            };
            match request(op)? {
                Answer::Placed { placed } => {
                    println!("{}", placed.line(&name, &target, &var));
                    if let Some(warning) = &placed.warning {
                        eprintln!("storm-runtime secret: warning: {warning}");
                    }
                    Ok(0)
                }
                _ => Err(Failure::local(
                    "bad_answer",
                    "unexpected answer from the host",
                )),
            }
        }
        Command::Place {
            name,
            newline,
            command,
            var,
            mode,
            with,
            ..
        } => {
            if var.is_some() || mode.is_some() || with.is_some() {
                return Err(Failure::local(
                    "bad_request",
                    "--as, --mode and --with go with --ssh",
                ));
            }
            check_names(std::slice::from_ref(&name))?;
            let mut values = match request(Op::Get { names: vec![name] })? {
                Answer::Values { values } => values,
                _ => {
                    return Err(Failure::local(
                        "bad_answer",
                        "unexpected answer from the host",
                    ));
                }
            };
            let value = values
                .pop()
                .ok_or_else(|| Failure::local("bad_answer", "the host sent no value"))?;
            #[cfg(unix)]
            if value.value.expose().len() <= EXEC_PIPE_MAX {
                return place_exec(command, value.value, newline);
            }
            pipe_to(command, value.value, newline)
        }
        Command::Generate {
            name,
            length,
            charset,
            description,
        } => {
            check_names(std::slice::from_ref(&name))?;
            let op = Op::Generate {
                name,
                length,
                charset: charset.map(|c| c.as_str().to_string()),
                description,
            };
            match request(op)? {
                Answer::Created { created } => {
                    println!(
                        "created {} (fingerprint {})",
                        created.name, created.fingerprint
                    );
                    Ok(0)
                }
                _ => Err(Failure::local(
                    "bad_answer",
                    "unexpected answer from the host",
                )),
            }
        }
    }
}

fn check_names(names: &[String]) -> Result<(), Failure> {
    if names.is_empty() || names.len() > MAX_NAMES {
        return Err(Failure::local("bad_name", "give between 1 and 64 names"));
    }
    match names.iter().find(|n| !valid_name(n)) {
        Some(n) => Err(Failure {
            code: "bad_name".into(),
            name: Some(n.clone()),
            message: "names are upper case letters, digits and _".into(),
        }),
        None => Ok(()),
    }
}

fn program(command: &[OsString]) -> Result<std::process::Command, Failure> {
    let (program, args) = command
        .split_first()
        .ok_or_else(|| Failure::local("bad_command", "no command after --"))?;
    let mut cmd = std::process::Command::new(program);
    cmd.args(args);
    Ok(cmd)
}

fn spawn_failure(program: &OsString, e: &std::io::Error) -> Failure {
    Failure::local(
        "exec_failed",
        format!("cannot run {}: {}", program.to_string_lossy(), e.kind()),
    )
}

#[cfg(unix)]
fn exec_with_env(command: Vec<OsString>, values: Vec<Named>) -> Result<i32, Failure> {
    use std::os::unix::process::CommandExt;
    let mut cmd = program(&command)?;
    for v in &values {
        cmd.env(&v.name, v.value.expose());
    }
    // Replaces this process: the child is the agent's own descendant, so its
    // signals, exit status and output redaction are the session's.
    let e = cmd.exec();
    Err(spawn_failure(&command[0], &e))
}

#[cfg(not(unix))]
fn exec_with_env(_: Vec<OsString>, _: Vec<Named>) -> Result<i32, Failure> {
    Err(Failure::local(
        "unsupported_platform",
        "secrets are not available on Windows",
    ))
}

fn exit_code(status: std::process::ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return 128 + signal;
        }
    }
    status.code().unwrap_or(1)
}

/// Up to what a pipe holds on every Unix we run on, so the write never blocks
/// before the command exists.
#[cfg(unix)]
const EXEC_PIPE_MAX: usize = 8 * 1024;

/// The value goes into a pipe whose write end is closed here, and this
/// process becomes the command with the read end as its stdin: nothing is
/// left running to be orphaned by a signal.
#[cfg(unix)]
fn place_exec(
    command: Vec<OsString>,
    value: SecretOsString,
    newline: bool,
) -> Result<i32, Failure> {
    use std::os::unix::process::CommandExt;
    let mut cmd = program(&command)?;
    let (reader, mut writer) = std::io::pipe()
        .map_err(|e| Failure::local("exec_failed", format!("no pipe: {}", e.kind())))?;
    let mut bytes = Vec::with_capacity(value.expose().len() + 1);
    bytes.extend_from_slice(value.expose().as_encoded_bytes());
    if newline {
        bytes.push(b'\n');
    }
    let wrote = writer.write_all(&bytes);
    wipe(&mut bytes);
    drop(value);
    drop(writer);
    wrote.map_err(|e| Failure::local("exec_failed", format!("no pipe: {}", e.kind())))?;
    cmd.stdin(std::process::Stdio::from(reader));
    let e = cmd.exec();
    Err(spawn_failure(&command[0], &e))
}

fn pipe_to(command: Vec<OsString>, value: SecretOsString, newline: bool) -> Result<i32, Failure> {
    let mut cmd = program(&command)?;
    cmd.stdin(std::process::Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| spawn_failure(&command[0], &e))?;
    if let Some(mut stdin) = child.stdin.take() {
        let mut bytes = value.expose().as_encoded_bytes().to_vec();
        if newline {
            bytes.push(b'\n');
        }
        // A command that stops reading early is its own business.
        let _ = stdin.write_all(&bytes);
        wipe(&mut bytes);
    }
    drop(value);
    let status = child.wait().map_err(|e| {
        Failure::local(
            "exec_failed",
            format!("waiting for the command: {}", e.kind()),
        )
    })?;
    Ok(exit_code(status))
}

// ---- the wire --------------------------------------------------------------

/// One line from the CLI to the host daemon. `secret` is what tells it from
/// every other line on the socket.
#[derive(Debug, Deserialize, Serialize)]
pub struct SecretLine {
    pub handle: String,
    pub secret: Op,
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    Get {
        names: Vec<String>,
    },
    GetSet {
        set: String,
    },
    Generate {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        length: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        charset: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
    },
    Place {
        name: String,
        target: Target,
        var: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        with: Option<String>,
        quote: String,
    },
}

/// What the server did for a `place --ssh`.
#[derive(Debug, Deserialize, Serialize)]
pub struct Placed {
    pub status: String,
    #[serde(default)]
    pub created: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

impl Placed {
    /// The one line the CLI prints; it has no value to print.
    pub fn line(&self, name: &str, target: &Target, var: &str) -> String {
        let at = format!("{}:{}", target.host, target.path);
        let unverified = if self.status == "placed_unverified" {
            ", could not be read back: the file is over 1 MiB"
        } else {
            ""
        };
        match (self.status.as_str(), &self.backup_path) {
            ("unchanged", _) => {
                format!("unchanged {name} as {var} in {at} (it already had that value)")
            }
            (_, Some(backup)) => {
                format!("placed {name} as {var} in {at} (backup: {backup}{unverified})")
            }
            _ => format!("placed {name} as {var} in {at} (new file, no backup{unverified})"),
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Named {
    pub name: String,
    pub value: SecretOsString,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Created {
    pub name: String,
    pub fingerprint: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct ErrorBody {
    pub code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// The host's one-line answer.
#[derive(Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub enum Answer {
    Values { values: Vec<Named> },
    Created { created: Created },
    Placed { placed: Placed },
    Error { error: ErrorBody },
    Refused { storm_error: String },
}

impl<'de> Deserialize<'de> for SecretOsString {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(SecretOsString::new(OsString::from(String::deserialize(d)?)))
    }
}

impl Serialize for SecretOsString {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self.expose().to_str() {
            Some(text) => s.serialize_str(text),
            None => Err(serde::ser::Error::custom("not text")),
        }
    }
}

/// Asks the host. A refusal, or any answer but the one asked for, is a
/// [`Failure`] with nothing run.
fn request(op: Op) -> Result<Answer, Failure> {
    let handle = std::env::var(HANDLE_ENV)
        .or_else(|_| std::env::var(crate::harness::HANDLE_ENV))
        .or_else(|_| std::env::var(crate::mcp::HANDLE_ENV))
        .map_err(|_| {
            Failure::local(
                "not_in_a_session",
                "this is not running inside a Storm agent session",
            )
        })?;
    let socket = std::env::var_os(crate::mcp::SOCKET_ENV).ok_or_else(|| {
        Failure::local(
            "not_in_a_session",
            "this is not running inside a Storm agent session",
        )
    })?;
    let op_is_place = matches!(op, Op::Place { .. });
    let mut line = serde_json::to_vec(&SecretLine { handle, secret: op })
        .map_err(|_| Failure::local("bad_request", "cannot encode the request"))?;
    line.push(b'\n');
    let unreachable = || Failure::local("host_unreachable", "the Storm host did not answer");
    let mut stream =
        crate::platform::ipc::connect_blocking(socket.as_os_str()).map_err(|_| unreachable())?;
    stream.write_all(&line).map_err(|_| unreachable())?;
    stream.set_read_timeout(Some(match &op_is_place {
        true => PLACE_TIMEOUT,
        false => READ_TIMEOUT,
    }));
    let mut answer = stream
        .read_line_bytes(MAX_ANSWER)
        .map_err(|e| match e.kind() {
            // An older host reads a line it does not know and closes.
            std::io::ErrorKind::UnexpectedEof => Failure::local(
                "unsupported_host",
                "this host doesn't support credentials yet \u{2014} update storm-runtime",
            ),
            _ => unreachable(),
        })?;
    let parsed = serde_json::from_slice::<Answer>(&answer);
    wipe(&mut answer);
    match parsed {
        Ok(Answer::Error { error }) => Err(Failure {
            message: error.message.unwrap_or_else(|| "refused".to_string()),
            code: error.code,
            name: error.name,
        }),
        Ok(Answer::Refused { storm_error }) => Err(Failure::local(
            &storm_error,
            "the host refused this session's request",
        )),
        Ok(other) => Ok(other),
        Err(_) => Err(Failure::local(
            "bad_answer",
            "the host's answer was not understood",
        )),
    }
}

// ---- the host's pull -------------------------------------------------------

/// Whether a request's names are well formed. The host checks before it asks
/// the server anything: a name becomes a URL segment, and nothing but the
/// credential name grammar may.
pub fn validate(op: &Op) -> Result<(), ErrorBody> {
    let bad = |name: &str, message: &str| ErrorBody {
        code: "bad_name".into(),
        name: Some(
            name.chars()
                .filter(|c| c.is_ascii_graphic())
                .take(64)
                .collect(),
        ),
        message: Some(message.into()),
    };
    match op {
        Op::Get { names } => {
            if names.is_empty() || names.len() > MAX_NAMES {
                return Err(ErrorBody {
                    code: "bad_name".into(),
                    name: None,
                    message: Some("give between 1 and 64 names".into()),
                });
            }
            match names.iter().find(|n| !valid_name(n)) {
                Some(n) => Err(bad(n, "names are upper case letters, digits and _")),
                None => Ok(()),
            }
        }
        Op::GetSet { set } if !valid_set_name(set) => {
            Err(bad(set, "set names are lower case letters, digits and -"))
        }
        Op::Generate { name, .. } if !valid_name(name) => {
            Err(bad(name, "names are upper case letters, digits and _"))
        }
        Op::Place {
            name,
            target,
            var,
            mode,
            with,
            quote,
        } => {
            if !valid_name(name) {
                return Err(bad(name, "names are upper case letters, digits and _"));
            }
            if let Some(with) = with.as_deref().filter(|w| !valid_name(w)) {
                return Err(bad(with, "names are upper case letters, digits and _"));
            }
            let refuse = |code: &str, message: &str| ErrorBody {
                code: code.into(),
                name: None,
                message: Some(message.into()),
            };
            let well_formed = parse_target(&format!(
                "{}@{}:{}:{}",
                target.user,
                if target.host.contains(':') {
                    format!("[{}]", target.host)
                } else {
                    target.host.clone()
                },
                target.port,
                target.path
            ))
            .is_some_and(|t| t == *target);
            if !well_formed {
                return Err(refuse(
                    "bad_target",
                    "not a user@host[:port]:/absolute/path target",
                ));
            }
            if !valid_var(var) {
                return Err(refuse("bad_var", "--as takes a name like APP_TOKEN"));
            }
            if mode
                .as_deref()
                .is_some_and(|m| normalise_mode(m).as_deref() != Some(m))
            {
                return Err(refuse("bad_mode", "--mode takes octal digits, such as 600"));
            }
            if !matches!(quote.as_str(), "none" | "single" | "double") {
                return Err(refuse("bad_quote", "--quote is none, single or double"));
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

#[derive(Debug)]
pub enum PullError {
    Unsupported,
    Refused {
        code: String,
        message: Option<String>,
    },
    Unreachable,
}

impl PullError {
    pub fn into_body(self, name: Option<&str>) -> ErrorBody {
        match self {
            Self::Unsupported => ErrorBody {
                code: UNSUPPORTED.into(),
                name: None,
                message: Some(UNSUPPORTED_TEXT.into()),
            },
            Self::Refused { code, message } => ErrorBody {
                code,
                name: name.map(str::to_string),
                message: message.map(|m| {
                    // The server's text is "NAME: reason"; the CLI prefixes the name.
                    m.split_once(": ").map_or(m.clone(), |(_, r)| r.to_string())
                }),
            },
            Self::Unreachable => ErrorBody {
                code: "storm_unreachable".into(),
                name: None,
                message: Some("the Storm server could not be reached".into()),
            },
        }
    }
}

#[derive(Deserialize)]
struct Refusal {
    error: String,
    #[serde(default)]
    message: Option<String>,
}

#[derive(Deserialize)]
struct One {
    name: String,
    value: SecretOsString,
}

#[derive(Deserialize)]
struct Set {
    members: Vec<One>,
}

/// What a host sends the server for one session's pull.
pub const IDENTITY_HEADER: &str = "x-storm-identity";
pub const IDENTITY_VERIFIED: &str = "verified";
pub const IDENTITY_UNVERIFIED: &str = "unverified";

/// Where and as whom the host asks. `identity` is whether a connector to this
/// host's socket is proved to be the session's own (decision 135/136i): the
/// server serves workspace-scoped secrets only when it is.
pub struct Server<'a> {
    pub http: &'a reqwest::Client,
    pub base: &'a str,
    pub token: &'a str,
    pub session: &'a str,
    pub identity: &'a str,
}

impl Server<'_> {
    /// `{base}/v1/runtime/sessions/{session}/{tail…}`, each part pushed as
    /// one path segment, so no part can add a `/`, `?` or `#`.
    fn url(&self, tail: &[&str]) -> Result<reqwest::Url, PullError> {
        let mut url = reqwest::Url::parse(self.base).map_err(|_| PullError::Unreachable)?;
        url.path_segments_mut()
            .map_err(|_| PullError::Unreachable)?
            .pop_if_empty()
            .extend(["v1", "runtime", "sessions", self.session])
            .extend(tail);
        Ok(url)
    }

    fn get(&self, tail: &[&str]) -> Result<reqwest::RequestBuilder, PullError> {
        Ok(self
            .http
            .get(self.url(tail)?)
            .bearer_auth(self.token)
            .header(IDENTITY_HEADER, self.identity))
    }
}

async fn fetch(
    request: reqwest::RequestBuilder,
    on_unauthorized: &tokio::sync::Notify,
) -> Result<Vec<u8>, PullError> {
    fetch_within(request, on_unauthorized, PULL_TIMEOUT).await
}

async fn fetch_within(
    request: reqwest::RequestBuilder,
    on_unauthorized: &tokio::sync::Notify,
    timeout: Duration,
) -> Result<Vec<u8>, PullError> {
    let response = request
        .timeout(timeout)
        .send()
        .await
        .map_err(|_| PullError::Unreachable)?;
    let status = response.status();
    if status == reqwest::StatusCode::UNAUTHORIZED {
        on_unauthorized.notify_one();
    }
    let mut body = Vec::from(response.bytes().await.map_err(|_| PullError::Unreachable)?);
    if status.is_success() {
        return Ok(body);
    }
    let refusal = serde_json::from_slice::<Refusal>(&body).ok();
    wipe(&mut body);
    match refusal {
        Some(r) if SERVER_CODES.contains(&r.error.as_str()) => Err(PullError::Refused {
            code: r.error,
            message: r.message,
        }),
        _ if status == reqwest::StatusCode::NOT_FOUND
            || status == reqwest::StatusCode::METHOD_NOT_ALLOWED =>
        {
            Err(PullError::Unsupported)
        }
        _ => Err(PullError::Refused {
            code: "refused".into(),
            message: Some(format!("the server answered {}", status.as_u16())),
        }),
    }
}

fn parse<T: serde::de::DeserializeOwned>(mut body: Vec<u8>) -> Result<T, PullError> {
    let parsed = serde_json::from_slice(&body);
    wipe(&mut body);
    parsed.map_err(|_| PullError::Refused {
        code: "bad_answer".into(),
        message: Some("the server's answer was not understood".into()),
    })
}

async fn pull_one(
    server: &Server<'_>,
    name: &str,
    on_unauthorized: &tokio::sync::Notify,
) -> Result<Named, PullError> {
    let request = server.get(&["credentials", "secret", name])?;
    let one: One = parse(fetch(request, on_unauthorized).await?)?;
    Ok(Named {
        name: one.name,
        value: one.value,
    })
}

/// Every name, a few at a time; the first refusal (in request order) wins
/// and the rest are dropped.
pub async fn pull_many(
    server: &Server<'_>,
    names: &[String],
    on_unauthorized: &tokio::sync::Notify,
) -> Result<Vec<Named>, (String, PullError)> {
    let mut out = Vec::with_capacity(names.len());
    for batch in names.chunks(PULL_PARALLEL) {
        let pulled = futures_util::future::join_all(
            batch
                .iter()
                .map(|name| pull_one(server, name, on_unauthorized)),
        )
        .await;
        for (name, got) in batch.iter().zip(pulled) {
            out.push(got.map_err(|e| (name.clone(), e))?);
        }
    }
    Ok(out)
}

pub async fn pull_set(
    server: &Server<'_>,
    set: &str,
    on_unauthorized: &tokio::sync::Notify,
) -> Result<Vec<Named>, PullError> {
    let request = server.get(&["credential-sets", set])?;
    let set: Set = parse(fetch(request, on_unauthorized).await?)?;
    Ok(set
        .members
        .into_iter()
        .map(|m| Named {
            name: m.name,
            value: m.value,
        })
        .collect())
}

/// The body of the generate request: only what the server reads.
#[derive(Serialize)]
struct GenerateBody<'a> {
    name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    length: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    charset: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<&'a str>,
}

pub async fn generate(
    server: &Server<'_>,
    op: &Op,
    on_unauthorized: &tokio::sync::Notify,
) -> Result<Created, PullError> {
    let Op::Generate {
        name,
        length,
        charset,
        description,
    } = op
    else {
        return Err(PullError::Unsupported);
    };
    let url = server.url(&["credentials", "secret"])?;
    let request = server
        .http
        .post(url)
        .bearer_auth(server.token)
        .header(IDENTITY_HEADER, server.identity)
        .json(&GenerateBody {
            name,
            length: *length,
            charset: charset.as_deref(),
            description: description.as_deref(),
        });
    parse(fetch(request, on_unauthorized).await?)
}

/// What the server reads for a placement: no value anywhere in it.
#[derive(Serialize)]
struct PlaceBody<'a> {
    target: &'a Target,
    var: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    mode: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    with: Option<&'a str>,
    quote: &'a str,
}

pub async fn place(
    server: &Server<'_>,
    op: &Op,
    on_unauthorized: &tokio::sync::Notify,
) -> Result<Placed, PullError> {
    let Op::Place {
        name,
        target,
        var,
        mode,
        with,
        quote,
    } = op
    else {
        return Err(PullError::Unsupported);
    };
    let url = server.url(&["credentials", "secret", name, "place"])?;
    let request = server
        .http
        .post(url)
        .bearer_auth(server.token)
        .header(IDENTITY_HEADER, server.identity)
        .json(&PlaceBody {
            target,
            var,
            mode: mode.as_deref(),
            with: with.as_deref(),
            quote,
        });
    parse(fetch_within(request, on_unauthorized, PLACE_TIMEOUT).await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(subcommand)]
        command: Command,
    }

    fn parse_args(args: &[&str]) -> Result<Command, clap::Error> {
        Cli::try_parse_from(std::iter::once("secret").chain(args.iter().copied()))
            .map(|c| c.command)
    }

    #[test]
    fn run_takes_names_and_a_command_after_the_separator() {
        let Command::Run {
            set,
            names,
            command,
        } = parse_args(&["run", "A_KEY", "B_KEY", "--", "echo", "-n", "hi"]).unwrap()
        else {
            panic!()
        };
        assert_eq!(set, None);
        assert_eq!(names, ["A_KEY", "B_KEY"]);
        assert_eq!(command, ["echo", "-n", "hi"]);
    }

    #[test]
    fn run_takes_a_set_but_not_both() {
        assert!(matches!(
            parse_args(&["run", "--set", "staging", "--", "true"]).unwrap(),
            Command::Run { set: Some(_), .. }
        ));
        assert!(parse_args(&["run", "--set", "staging", "A", "--", "true"]).is_err());
        assert!(parse_args(&["run", "--", "true"]).is_err());
        assert!(parse_args(&["run", "A"]).is_err());
    }

    #[test]
    fn place_needs_pipe_and_a_command() {
        assert!(parse_args(&["place", "A_KEY", "--", "cat"]).is_err());
        let Command::Place {
            newline, command, ..
        } = parse_args(&["place", "A_KEY", "--pipe", "--newline", "--", "cat"]).unwrap()
        else {
            panic!()
        };
        assert!(newline);
        assert_eq!(command, ["cat"]);
        assert!(parse_args(&["place", "A_KEY", "--pipe"]).is_err());
    }

    #[test]
    fn place_takes_a_pipe_or_an_ssh_target_but_not_both() {
        let Command::Place {
            ssh,
            var,
            mode,
            with,
            quote,
            ..
        } = parse_args(&[
            "place",
            "A_KEY",
            "--ssh",
            "deploy@app.example:2222:/srv/.env",
            "--as",
            "APP_TOKEN",
            "--mode",
            "600",
            "--with",
            "DEPLOY",
            "--quote",
            "single",
        ])
        .unwrap()
        else {
            panic!()
        };
        assert_eq!(ssh.as_deref(), Some("deploy@app.example:2222:/srv/.env"));
        assert_eq!(var.as_deref(), Some("APP_TOKEN"));
        assert_eq!(
            (mode.as_deref(), with.as_deref()),
            (Some("600"), Some("DEPLOY"))
        );
        assert_eq!(quote, QuoteMode::Single);
        assert!(parse_args(&["place", "A", "--ssh", "u@h:/x"]).is_err());
        assert!(
            parse_args(&[
                "place", "A", "--ssh", "u@h:/x", "--as", "V", "--pipe", "--", "cat"
            ])
            .is_err()
        );
        assert!(parse_args(&["place", "A", "--ssh", "u@h:/x", "--as", "V", "--", "cat"]).is_err());
        assert!(
            parse_args(&["place", "A", "--ssh", "u@h:/x", "--as", "V", "--quote", "x"]).is_err()
        );
    }

    #[test]
    fn targets_parse_with_an_optional_port_and_a_required_user() {
        let t = |s: &str| parse_target(s).map(|t| (t.user, t.host, t.port, t.path));
        let some =
            |u: &str, h: &str, p: u16, path: &str| Some((u.into(), h.into(), p, path.into()));
        assert_eq!(
            t("deploy@app.example:/srv/.env"),
            some("deploy", "app.example", 22, "/srv/.env")
        );
        assert_eq!(
            t("d@h:2222:/srv/a b/.env"),
            some("d", "h", 2222, "/srv/a b/.env")
        );
        assert_eq!(t("d@[::1]:2200:/x"), some("d", "::1", 2200, "/x"));
        assert_eq!(t("d@[fe80::1]:/x"), some("d", "fe80::1", 22, "/x"));
        for bad in [
            "h:/x",
            "@h:/x",
            "d@:/x",
            "d@h",
            "d@h:x",
            "d@h:rel",
            "d@h:0:/x",
            "d@h:70000:/x",
            "d@h:/",
            "d@h:/x/",
            "d@h:/a\nb",
            "d@-h:/x",
            "d@h h:/x",
            "d@h;x:/x",
            "a b@h:/x",
            "d@[nothost]:/x",
            "d@h:22:",
        ] {
            assert_eq!(t(bad), None, "{bad:?}");
        }
        assert_eq!(normalise_mode("0640").as_deref(), Some("640"));
        assert_eq!(normalise_mode("4755"), None);
        assert!(valid_var("APP_TOKEN") && !valid_var("1A") && !valid_var("A=B"));
    }

    #[test]
    fn a_placement_line_never_holds_a_value() {
        let target = parse_target("d@app.example:/srv/.env").unwrap();
        let placed = |status: &str, backup: Option<&str>| Placed {
            status: status.into(),
            created: backup.is_none(),
            backup_path: backup.map(String::from),
            warning: None,
        };
        assert_eq!(
            placed("placed", Some("/srv/.env.storm-bak-1")).line("K", &target, "V"),
            "placed K as V in app.example:/srv/.env (backup: /srv/.env.storm-bak-1)"
        );
        assert!(
            placed("unchanged", None)
                .line("K", &target, "V")
                .starts_with("unchanged K as V")
        );
    }

    #[test]
    fn generate_takes_length_charset_and_description() {
        let Command::Generate {
            name,
            length,
            charset,
            description,
        } = parse_args(&[
            "generate",
            "NEW_KEY",
            "--length",
            "48",
            "--charset",
            "hex",
            "--description",
            "for ci",
        ])
        .unwrap()
        else {
            panic!()
        };
        assert_eq!(
            (name.as_str(), length, charset, description.as_deref()),
            ("NEW_KEY", Some(48), Some(Charset::Hex), Some("for ci"))
        );
        assert!(parse_args(&["generate", "K", "--charset", "rot13"]).is_err());
    }

    #[test]
    fn help_says_values_never_print() {
        #[derive(Parser)]
        #[command(about = ABOUT, long_about = LONG_ABOUT)]
        struct Top {
            #[command(subcommand)]
            command: Command,
        }
        let err = Top::try_parse_from(["secret", "--help"]).err().unwrap();
        let text = err.to_string();
        assert!(text.contains("never printed"), "{text}");
        assert!(text.contains("list_credentials"), "{text}");
        assert!(text.contains("shorter than 8 bytes"), "{text}");
    }

    #[test]
    fn names_are_checked_before_asking() {
        assert!(check_names(&["GOOD_1".into()]).is_ok());
        assert_eq!(check_names(&["bad".into()]).unwrap_err().code, "bad_name");
        assert!(check_names(&[]).is_err());
    }

    #[test]
    fn a_line_carries_the_op_and_never_looks_like_another_line() {
        let line = serde_json::to_string(&SecretLine {
            handle: "h".into(),
            secret: Op::Get {
                names: vec!["A_KEY".into()],
            },
        })
        .unwrap();
        assert_eq!(
            line,
            r#"{"handle":"h","secret":{"op":"get","names":["A_KEY"]}}"#
        );
        assert!(serde_json::from_str::<crate::harness::HarnessLine>(&line).is_err());
        assert!(serde_json::from_str::<crate::mcp::BridgeLine>(&line).is_err());
        assert!(serde_json::from_str::<SecretLine>(&line).is_ok());
    }

    #[test]
    fn an_answer_with_a_value_never_prints_it() {
        let answer: Answer =
            serde_json::from_str(r#"{"values":[{"name":"A_KEY","value":"hunter2-hunter2"}]}"#)
                .unwrap();
        assert!(!format!("{answer:?}").contains("hunter2"));
    }

    #[test]
    #[cfg(unix)]
    fn a_pipe_gets_the_value_without_a_newline() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        let script = format!("cat > {}", out.display());
        let code = pipe_to(
            vec!["sh".into(), "-c".into(), script.into()],
            SecretOsString::new("piped-value-1"),
            false,
        )
        .unwrap();
        assert_eq!(code, 0);
        assert_eq!(std::fs::read(&out).unwrap(), b"piped-value-1");
        let code = pipe_to(
            vec![
                "sh".into(),
                "-c".into(),
                format!("cat > {}; exit 7", out.display()).into(),
            ],
            SecretOsString::new("piped-value-1"),
            true,
        )
        .unwrap();
        assert_eq!(code, 7);
        assert_eq!(std::fs::read(&out).unwrap(), b"piped-value-1\n");
    }
}
