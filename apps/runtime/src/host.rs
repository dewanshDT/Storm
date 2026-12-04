//! `storm-runtime serve`: the Runtime Host daemon (freeze §5, §11.5, §13;
//! decision 77c).
//!
//! **The link.** One loop: verify the server, prove the key, open the command
//! stream, send `hello`, handle commands until the stream drops, then do it
//! again with backoff from 1 s to 60 s.
//!
//! **Output.** One uploader task per session posts its ring from the last
//! offset the server acknowledged, then any pending status. A session's ending
//! is posted only after its output has drained. Output survives a link drop:
//! the ring holds it, and the uploader retries until the link is back.
//!
//! **Restarts.** `sessions.json` lists the sessions this host is running. A
//! host that restarts finds them dead, and reports each one as
//! `failed (host_restart)` in its first `hello`.
//!
//! **Revocation.** When the server refuses the key, every session is ended,
//! `host.json` becomes `host.json.revoked` (AM36) and the daemon exits
//! non-zero (freeze §5.6). An execution plane nobody can see must not keep
//! running agents.
//!
//! **Shutdown** (AM37). On SIGTERM or SIGINT, [`Host::shutdown`] ends every
//! session's process group and waits for them. Their endings are **not**
//! posted: `sessions.json` keeps them, so the next `hello` reports each as
//! `failed (host_restart)`, exactly as after a crash (§13). Nothing a session
//! spawned outlives the host, whichever service manager runs it.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use data_encoding::BASE64;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::{Notify, RwLock, watch};

use crate::cli::DEFAULT_GRACE;
use crate::client::{Refused, ServerClient};
use crate::config::{RuntimeConfig, list_workspaces, resolve_workspace, workspace_paths};
use crate::identity::{HostConfig, HostKey};
use crate::provider::{
    Availability, Interaction, InteractionSpec, Provider, ProviderSession, SessionEvents,
    SessionSpec, TerminalSize,
};
use crate::scrollback::{Read, Scrollback};
use crate::status::{EndReason, SessionEnd};
use crate::terminal::{Notice, NoticeObserver, SchemeReportObserver, Title, TitleObserver};

const SESSIONS_FILE: &str = "sessions.json";
const BATCH: usize = 64 * 1024;
const COALESCE: Duration = Duration::from_millis(20);
/// Pasted images (D15 AM46): where they land, and the bounds on fetching one.
const INBOX: &str = "inbox";
const MAX_IMAGE_BYTES: u64 = 10 * 1024 * 1024;
const IMAGE_FETCH_TIMEOUT: Duration = Duration::from_secs(25);
/// At most one title report per session per this long (D15 AM43).
const TITLE_EVERY: Duration = Duration::from_secs(1);
/// A change in what the program or its hooks say needs the person is not
/// held for [`TITLE_EVERY`] (decision 155), only for this long.
const PROGRAM_EVERY: Duration = Duration::from_millis(100);
/// At most this many terminal notices (OSC 9/777/99; decision 161, AM126)
/// accepted per session each rolling minute. The rest are dropped and
/// counted.
const NOTICE_CAP_PER_MINUTE: u32 = 10;
/// A safety bound on the backlog itself, well above the per-minute cap: a
/// status post normally drains it within [`PROGRAM_EVERY`], so this only
/// matters while the link is down for minutes at a time.
const NOTICE_QUEUE_MAX: usize = 4 * NOTICE_CAP_PER_MINUTE as usize;
/// How long a provider may take to start a session. A start that has not
/// returned by then is reported `failed (start_failure)`, and whatever it
/// later returns is stopped: a start that hangs costs its own session, never
/// the link (B-0).
/// How often the host tells the server it is alive (B-1), and how long the
/// link may carry nothing — the server's keepalives come every 15 s — before
/// the host takes it for dead and reconnects.
const HEARTBEAT: Duration = Duration::from_secs(15);
const LINK_IDLE: Duration = Duration::from_secs(45);
/// How often a host looks for newer agent CLIs (133-5).
const AUTO_UPDATE_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
/// How often a host looks again whether its agents are signed in (153-S4),
/// and how soon a link-up, a refresh or a session's end may look again.
const SIGN_IN_EVERY: Duration = Duration::from_secs(10 * 60);
const SIGN_IN_MIN: Duration = Duration::from_secs(30);
/// A child's: the helper's 660 s for its workspace, then a start's own.
const CHILD_START_DEADLINE: Duration = if cfg!(test) {
    Duration::from_secs(10)
} else {
    Duration::from_secs(690)
};
const START_DEADLINE: Duration = if cfg!(test) {
    Duration::from_secs(1)
} else {
    Duration::from_secs(30)
};

/// The server's side of a session's ssh-agent: its keys, and its signatures.
#[cfg(unix)]
struct SshBackend {
    host: Arc<Host>,
    session: String,
}

#[cfg(unix)]
const SSH_TIMEOUT: Duration = Duration::from_secs(15);
#[cfg(unix)]
const SSH_BODY_MAX: usize = 64 * 1024;

#[cfg(unix)]
impl SshBackend {
    async fn answer(response: reqwest::Response) -> Result<Vec<u8>, String> {
        let ok = response.status().is_success();
        let body = response
            .bytes()
            .await
            .map_err(|_| "unreachable".to_string())?;
        if body.len() > SSH_BODY_MAX {
            return Err("bad_response".into());
        }
        if ok {
            return Ok(body.to_vec());
        }
        let code = serde_json::from_slice::<serde_json::Value>(&body)
            .ok()
            .and_then(|v| v["error"].as_str().map(str::to_string))
            .filter(|c| {
                (1..=64).contains(&c.len())
                    && c.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
            });
        Err(code.unwrap_or_else(|| "refused".into()))
    }
}

#[cfg(unix)]
impl crate::ssh_agent::Backend for SshBackend {
    fn keys(&self) -> crate::ssh_agent::BoxFuture<'_, Result<Vec<crate::ssh_agent::Key>, String>> {
        Box::pin(async move {
            #[derive(Deserialize)]
            struct Keys {
                keys: Vec<Named>,
            }
            #[derive(Deserialize)]
            struct Named {
                name: String,
                public_key: String,
            }
            let token = self
                .host
                .token
                .read()
                .await
                .clone()
                .ok_or_else(|| "no_token".to_string())?;
            let response = self
                .host
                .client
                .http()
                .get(format!(
                    "{}/v1/runtime/sessions/{}/credentials/ssh/keys",
                    self.host.client.base(),
                    self.session
                ))
                .bearer_auth(token)
                .header(
                    crate::secret::IDENTITY_HEADER,
                    self.host.credential_identity(),
                )
                .timeout(SSH_TIMEOUT)
                .send()
                .await
                .map_err(|_| "unreachable".to_string())?;
            if response.status() == reqwest::StatusCode::UNAUTHORIZED {
                self.host.reauth.notify_one();
            }
            let body = Self::answer(response).await?;
            let keys: Keys =
                serde_json::from_slice(&body).map_err(|_| "bad_response".to_string())?;
            Ok(keys
                .keys
                .into_iter()
                .filter_map(|k| {
                    Some(crate::ssh_agent::Key {
                        blob: crate::ssh_agent::blob_of_line(&k.public_key)?,
                        name: k.name,
                    })
                })
                .collect())
        })
    }

    fn sign<'a>(
        &'a self,
        key: &'a crate::ssh_agent::Key,
        data: &'a [u8],
        flags: u32,
        binds: &'a [crate::ssh_agent::Bind],
    ) -> crate::ssh_agent::BoxFuture<'a, Result<Vec<u8>, String>> {
        Box::pin(async move {
            use data_encoding::BASE64 as B64;
            let body = json!({
                "key": key.name,
                "data": B64.encode(data),
                "flags": flags,
                "binds": binds.iter().map(|b| json!({
                    "hostkey": B64.encode(&b.hostkey),
                    "session_id": B64.encode(&b.session_id),
                    "signature": B64.encode(&b.signature),
                    "is_forwarding": b.is_forwarding,
                })).collect::<Vec<_>>(),
            });
            let response = self
                .host
                .post_with_identity(
                    &format!("/v1/runtime/sessions/{}/credentials/ssh/sign", self.session),
                    &body,
                    Some(SSH_TIMEOUT),
                    self.host.credential_identity(),
                )
                .await
                .map_err(|_| "unreachable".to_string())?;
            let body = Self::answer(response).await?;
            #[derive(Deserialize)]
            struct Signed {
                signature: String,
            }
            let signed: Signed =
                serde_json::from_slice(&body).map_err(|_| "bad_response".to_string())?;
            B64.decode(signed.signature.as_bytes())
                .map_err(|_| "bad_response".to_string())
        })
    }
}

/// The credential kinds a `start` says this session may use (decision 165).
#[derive(Debug, Default, Deserialize)]
pub struct StartCredentials {
    #[serde(default)]
    pub ssh: bool,
    /// The http credentials in scope, by name (decision 165-6).
    #[serde(default)]
    pub http: Vec<String>,
}

/// What the loopback broker presents to the server as this host.
struct BrokerAuth(
    Arc<Host>,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))] String,
);

impl crate::http_broker::Auth for BrokerAuth {
    fn token(&self) -> crate::http_broker::BoxFuture<'_, Option<String>> {
        Box::pin(async move { self.0.token.read().await.clone() })
    }

    fn unauthorized(&self) {
        self.0.reauth.notify_one();
    }

    fn peer_verified(&self, pids: Vec<i32>) -> crate::http_broker::BoxFuture<'_, bool> {
        Box::pin(async move {
            #[cfg(target_os = "linux")]
            {
                if pids.is_empty() || !self.0.peer_identity.verified() {
                    return false;
                }
                let Some(leader) = self.0.leader_of(&self.1).await else {
                    return false;
                };
                for pid in pids {
                    let Ok(process) = crate::platform::peer::Process::open(pid) else {
                        return false;
                    };
                    if verdict(Ok(process), Some(leader.clone())).await.is_err() {
                        return false;
                    }
                }
                true
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = pids;
                false
            }
        })
    }
}

/// The `start` fields that follow the ones every start has.
type StartExtras = (
    Option<String>,
    bool,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<StartCredentials>,
);

/// A command from the server (freeze §11.5).
// One lives per message, briefly: boxing `Start` would buy nothing.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
pub enum Command {
    #[serde(rename = "start")]
    Start {
        session: String,
        workspace: String,
        provider: String,
        #[serde(default)]
        interaction: Option<String>,
        terminal: Size,
        /// The connections this session may use (AM23): ids and slugs only.
        #[serde(default)]
        mcp: Vec<crate::mcp::McpGrant>,
        /// Started from a note: the launch gains the fixed opening prompt.
        #[serde(default)]
        context: bool,
        /// The agent's own session to resume (decision 89).
        #[serde(default)]
        resume: Option<String>,
        /// Token sync (AM69): the credential kind to pull before starting,
        /// never its value.
        #[serde(default)]
        provider_credential: Option<String>,
        /// The model the agent runs (decision 145b), passed as its own
        /// launch flag once `profile::model_args` accepts it. An older
        /// server's `spawn_asks` (134-8, retired by 145a) is ignored.
        #[serde(default)]
        model: Option<String>,
        /// The permission mode the person chose (decision 146b), mapped by
        /// `profile::permission_mode` to the agent's own flag or config;
        /// absent is `default`. A mode the agent does not take fails the
        /// start, never a silent fallback.
        #[serde(default)]
        permission_mode: Option<String>,
        /// Launched with the spawn switch on (146a): the spawn tools are
        /// allowed in the agent's own config.
        #[serde(default)]
        spawn: bool,
        /// A resume's predecessor (decision 136e): on an isolated host its
        /// kept conversation is what the new home gets.
        #[serde(default)]
        resumed_from: Option<String>,
        /// A spawned child's parent (134-5): `workspace` is the parent's, and
        /// the helper makes the child's own from it before it starts (137-1).
        #[serde(default)]
        child_of: Option<String>,
        /// Where the session starts instead of `workspace` (151 N6): a child
        /// on a host without child workspaces, or a resume of one. Checked
        /// canonical and inside a root here; never on an isolated host.
        #[serde(default)]
        cwd: Option<String>,
        /// A Shell's line to type once it is ready, without Enter (153-S3).
        /// Written to the PTY as input; never argv or the environment.
        #[serde(default)]
        typed_input: Option<String>,
        /// How the client draws the terminal (171-8): `COLORFGBG` in the
        /// session's environment. Absent or unknown sets nothing.
        #[serde(default)]
        terminal_brightness: Option<String>,
        /// What the server found in scope for this session (decision 165):
        /// absent from an old server, which leaves the environment alone.
        #[serde(default)]
        credentials: Option<StartCredentials>,
    },
    #[serde(rename = "end")]
    End { session: String },
    #[serde(rename = "terminal.input")]
    Input { session: String, data: String },
    #[serde(rename = "terminal.resize")]
    Resize {
        session: String,
        cols: u16,
        rows: u16,
    },
    #[serde(rename = "terminal.replay")]
    Replay { session: String, from: u64 },
    #[serde(rename = "refresh")]
    Refresh,
    /// An unsolicited upstream message for a session's bridge (spec §9).
    #[serde(rename = "mcp.message")]
    McpMessage {
        session: String,
        connection: String,
        message: serde_json::Value,
    },
    /// Install, update or remove an agent CLI (decision 133-4): an agent and
    /// an operation, never a URL, version or command.
    #[serde(rename = "agent.install")]
    AgentInstall {
        job: String,
        agent: String,
        op: crate::install::Op,
    },
    /// A pasted image to fetch and stage in the session's inbox (D15 AM46).
    #[serde(rename = "terminal.image")]
    TerminalImage {
        session: String,
        image: String,
        size: u64,
        blake3: String,
        ext: String,
    },
    /// A person's look at, Apply of or delete of a child's workspace
    /// (decision 137e, 137g), carried to the isolation helper. The host
    /// answers on `/v1/runtime/children/<request>`.
    #[serde(rename = "child.workspace")]
    ChildWorkspace {
        request: String,
        op: ChildOp,
        #[serde(default)]
        child: Option<String>,
        #[serde(default)]
        parent: Option<String>,
        #[serde(default)]
        target: Option<String>,
    },
    /// A person's new workspace (decision 141c): a folder in the first
    /// workspace root, a git repository if `git`. The host answers on
    /// `/v1/runtime/workspaces/<request>`.
    #[serde(rename = "workspace.create")]
    WorkspaceCreate {
        request: String,
        name: String,
        #[serde(default)]
        git: bool,
    },
    /// 145e: stop a child whose round is done, as `end` does, keeping its
    /// workspace for a resume, and report it `parked`.
    #[serde(rename = "park")]
    Park { session: String },
    /// 144c, 145d: the session has something unread up to `mark`
    /// (`events` for a parent, `message` for a child; 0 is nothing). Its
    /// waker, if its agent has one, wakes the agent once per mark.
    #[serde(rename = "wake")]
    Wake {
        session: String,
        kind: String,
        mark: i64,
    },
    /// Decision 162-2: the server asks for this host's live diagnostics
    /// bundle. Answered once, posting `request_id` and the bundle to
    /// `/v1/runtime/diag`.
    #[serde(rename = "diag")]
    Diag { request_id: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChildOp {
    List,
    Export,
    Import,
    Dispose,
}

impl Command {
    /// The wire name, for the log.
    fn kind(&self) -> &'static str {
        match self {
            Self::Start { .. } => "start",
            Self::End { .. } => "end",
            Self::Input { .. } => "terminal.input",
            Self::Resize { .. } => "terminal.resize",
            Self::Replay { .. } => "terminal.replay",
            Self::Refresh => "refresh",
            Self::McpMessage { .. } => "mcp.message",
            Self::TerminalImage { .. } => "terminal.image",
            Self::AgentInstall { .. } => "agent.install",
            Self::ChildWorkspace { .. } => "child.workspace",
            Self::WorkspaceCreate { .. } => "workspace.create",
            Self::Park { .. } => "park",
            Self::Wake { .. } => "wake",
            Self::Diag { .. } => "diag",
        }
    }

    /// The session a command is for, if it is for one.
    fn session(&self) -> Option<&str> {
        match self {
            Self::Start { session, .. }
            | Self::End { session }
            | Self::Input { session, .. }
            | Self::Resize { session, .. }
            | Self::Replay { session, .. }
            | Self::McpMessage { session, .. }
            | Self::TerminalImage { session, .. }
            | Self::Park { session }
            | Self::Wake { session, .. } => Some(session),
            Self::Refresh
            | Self::AgentInstall { .. }
            | Self::ChildWorkspace { .. }
            | Self::WorkspaceCreate { .. }
            | Self::Diag { .. } => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize)]
pub struct Size {
    pub cols: u16,
    pub rows: u16,
}

#[derive(Debug, Deserialize)]
struct Envelope {
    #[serde(default)]
    cmd_seq: u64,
    #[serde(flatten)]
    command: Command,
}

/// The runtime's side of one session: where its output lands and how it ended.
struct Events {
    ring: Mutex<Scrollback>,
    /// Secrets the host handed this session, cut from its output (165-4).
    redactor: Mutex<crate::output_redact::Redactor>,
    redact_watch: AtomicBool,
    ended: Mutex<Option<SessionEnd>>,
    wake: Notify,
    title: Mutex<TitleObserver>,
    /// The agent's terminal title names its conversation (decision 130);
    /// otherwise the session keeps its launch name.
    titles: bool,
    /// The agent's own session id, as last reported (decision 89).
    harness: Mutex<Option<String>>,
    /// The session's leader once the provider has started it (decision 135).
    leader: watch::Sender<Option<Arc<Leader>>>,
    /// A spawned child's own workspace, as the helper made it (137-1).
    child: Mutex<Option<crate::isolation::ChildWorkspace>>,
    /// Its adapter's hooks report a permission prompt (134-9), so its status
    /// reports say whether one is waiting. Off for every adapter until its
    /// G-134-7 passes.
    attention_hooks: bool,
    /// `permission_prompt` while the agent's own prompt waits, as its hooks
    /// last said.
    attention: Mutex<Option<&'static str>>,
    /// What its hooks or plugin report beyond its id, from its agent's
    /// gated lists (144b, 145c, 144c).
    hooks: crate::harness::Hooks,
    /// A spawned child: only a child's final message is a round's result.
    spawned: bool,
    /// 144b: its turn as its hooks last said (`working`, `idle`), and
    /// whether they said it hit a usage limit since.
    hook_activity: Mutex<Option<&'static str>>,
    usage_limit: Mutex<bool>,
    /// 144c, 145d: what Storm last said is unread (its kind and mark), the
    /// mark a waker last woke the agent for, and the number of the current
    /// waiter: one per session, an older one released.
    unread: watch::Sender<(Option<&'static str>, i64)>,
    woken: Mutex<i64>,
    waiter: watch::Sender<u64>,
    /// The number of the waiter holding its connection now, 0 for none.
    armed: AtomicU64,
    /// Set when the session ends, so its waiter lets go.
    gone: watch::Sender<bool>,
    /// 145g: the Claude Code transcript a child's `harness-said` last read,
    /// and where that read stopped. Held across one hook's exchange, so two
    /// hooks at once never read the same words.
    transcript: tokio::sync::Mutex<Option<(String, u64)>>,
    /// 145g's log lines, each once per session: its words reached the
    /// host, and why they did not.
    said_logged: Mutex<std::collections::HashSet<&'static str>>,
    /// Decision 155: set where the host answers the OSC 7501 probe.
    program: Option<Program>,
    /// Decision 161 (161-R1): OSC 9/777/99 desktop notifications, read on
    /// every session regardless of `titles` or `program`.
    notice_parser: Mutex<NoticeObserver>,
    notice_queue: NoticeQueue,
    /// 157g: the client's answers to its program's OSC 10/11 query, read
    /// from its input.
    answered: Mutex<crate::colour_answer::ColourAnswers>,
    /// Decision 157's theme catch-up fix: whether the program has DEC 2031
    /// (colour-scheme reports) on, read from its output, regardless of
    /// `titles`/`program`.
    scheme_report: Mutex<SchemeReportObserver>,
    /// 161-R1 fix 5: set by [`SessionEvents::draining`] once the reader has
    /// reached EOF. `upload` holds off an interim post while this is set
    /// and the session has not ended yet, so a notice parsed from the
    /// final bytes is never split from the end report.
    draining: AtomicBool,
}

/// A queued [`Notice`] with its per-session sequence number (161-R1 fix 2):
/// assigned once, at [`NoticeQueue::push`], so a retried status post (its
/// response lost, or a refusal) carries the same `seq` every time and the
/// server's `UNIQUE` key on `ses:<id>:osc:<seq>` makes the replay a no-op.
/// Never persisted: a host restart ends its sessions, so the counter needs
/// no durability.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct SeqNotice {
    seq: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    body: String,
    source_form: &'static str,
}

/// A session's terminal notices (OSC 9/777/99; decision 161, AM126), capped
/// at [`NOTICE_CAP_PER_MINUTE`]: past it, a new notice is dropped and
/// counted rather than queued without end. Queued notices are only removed
/// once [`Self::ack`] confirms the server has them, so a failed status post
/// never loses one.
#[derive(Default)]
struct NoticeQueue(Mutex<NoticeQueueState>);

#[derive(Default)]
struct NoticeQueueState {
    pending: VecDeque<SeqNotice>,
    window: (Option<Instant>, u32),
    dropped: u32,
    next_seq: u64,
}

impl NoticeQueue {
    fn push(&self, notices: Vec<Notice>, now: Instant) {
        if notices.is_empty() {
            return;
        }
        let mut s = self.0.lock().unwrap();
        for notice in notices {
            if s.window
                .0
                .is_none_or(|start| now.duration_since(start) >= Duration::from_secs(60))
            {
                s.window = (Some(now), 0);
            }
            if s.window.1 >= NOTICE_CAP_PER_MINUTE || s.pending.len() >= NOTICE_QUEUE_MAX {
                s.dropped += 1;
                continue;
            }
            s.window.1 += 1;
            s.next_seq += 1;
            let seq = s.next_seq;
            s.pending.push_back(SeqNotice {
                seq,
                title: notice.title,
                body: notice.body,
                source_form: notice.source_form,
            });
        }
    }

    /// What a status POST should carry: the queued notices, and how many
    /// were dropped since the last [`Self::ack`]. Nothing is removed yet,
    /// so a lost response or a refused post resends the same `seq`s.
    fn pending(&self) -> (Vec<SeqNotice>, u32) {
        let s = self.0.lock().unwrap();
        (s.pending.iter().cloned().collect(), s.dropped)
    }

    /// The server accepted the first `sent` queued notices and `dropped`
    /// drops reported by [`Self::pending`].
    fn ack(&self, sent: usize, dropped: u32) {
        let mut s = self.0.lock().unwrap();
        for _ in 0..sent {
            s.pending.pop_front();
        }
        s.dropped = s.dropped.saturating_sub(dropped);
    }
}

/// A session's OSC 7501 program status (decision 155).
struct Program {
    session: String,
    status: Mutex<crate::program_status::ProgramStatus>,
    /// The session's ordered input, made before `start`, so the reply is
    /// queued before any client can see a query in the same bytes.
    reply: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
    breaker: Arc<crate::program_status::Breaker>,
    no_record_logged: AtomicBool,
}

impl Program {
    fn take(&self, payloads: Vec<Vec<u8>>) {
        use crate::program_status::{PROBE_REPLY, Seen};
        let mut status = self.status.lock().unwrap();
        status.output_at(std::time::Instant::now());
        for data in payloads {
            match status.see(&data) {
                Seen::Answer => {
                    let queued = self.reply.send(PROBE_REPLY.to_vec()).is_ok();
                    tracing::debug!(session = %self.session, queued, "answered OSC 7501 ; ?");
                }
                Seen::Discarded(m) => {
                    let host_failures = self.breaker.failed();
                    tracing::warn!(
                        session = %self.session,
                        error = m.error.as_str(),
                        child = m.child,
                        session_failures = status.failures(),
                        host_failures,
                        "an OSC 7501 record did not parse"
                    );
                }
                _ => {}
            }
        }
    }

    fn report(&self) -> Option<crate::program_status::Report> {
        let now = std::time::Instant::now();
        let mut status = self.status.lock().unwrap();
        if status.no_record(now) && !self.no_record_logged.swap(true, Ordering::Relaxed) {
            tracing::debug!(session = %self.session, "no OSC 7501 record within 2 s; activity from the title");
        }
        status.report(now)
    }
}

impl Events {
    fn new(ring: usize, titles: bool, hooks: crate::harness::Hooks, spawned: bool) -> Self {
        Self {
            ring: Mutex::new(Scrollback::new(ring)),
            redactor: Mutex::default(),
            redact_watch: AtomicBool::new(false),
            ended: Mutex::new(None),
            wake: Notify::new(),
            title: Mutex::new(TitleObserver::default()),
            titles,
            harness: Mutex::new(None),
            leader: watch::channel(None).0,
            child: Mutex::new(None),
            attention_hooks: hooks.attention,
            attention: Mutex::new(None),
            hooks,
            spawned,
            hook_activity: Mutex::new(None),
            usage_limit: Mutex::new(false),
            unread: watch::channel((None, 0)).0,
            woken: Mutex::new(0),
            waiter: watch::channel(0).0,
            armed: AtomicU64::new(0),
            gone: watch::channel(false).0,
            transcript: tokio::sync::Mutex::new(None),
            said_logged: Mutex::new(Default::default()),
            program: None,
            notice_parser: Mutex::new(NoticeObserver::default()),
            notice_queue: NoticeQueue::default(),
            answered: Mutex::default(),
            scheme_report: Mutex::default(),
            draining: AtomicBool::new(false),
        }
    }

    /// Answers the session's OSC 7501 probe through `input` and reads its
    /// records (decision 155).
    fn with_program_status(
        mut self,
        session: &str,
        input: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
        breaker: Arc<crate::program_status::Breaker>,
    ) -> Self {
        self.title = Mutex::new(TitleObserver::new(self.titles, true));
        self.program = Some(Program {
            session: session.to_string(),
            status: Mutex::default(),
            reply: input,
            breaker,
            no_record_logged: AtomicBool::new(false),
        });
        self
    }

    fn program_report(&self) -> Option<crate::program_status::Report> {
        self.program.as_ref().and_then(Program::report)
    }

    /// Whether 145g's `what` is logged for the first time this session.
    fn said_first(&self, what: &'static str) -> bool {
        self.said_logged.lock().unwrap().insert(what)
    }

    /// The attention its hooks report now: a permission prompt first, then
    /// a usage limit (144b). `None` from a session whose hooks report
    /// neither, so its status reports carry no `attention` at all.
    fn attention_now(&self) -> Option<Option<&'static str>> {
        if !self.hooks.attention && !self.hooks.usage_limit {
            return None;
        }
        let prompt = self
            .attention_hooks
            .then(|| *self.attention.lock().unwrap())
            .flatten();
        let limit = (self.hooks.usage_limit && *self.usage_limit.lock().unwrap())
            .then_some(crate::harness::USAGE_LIMIT);
        Some(prompt.or(limit))
    }

    /// Reads a client's input for a colour answer; true when it changed
    /// what the session was told.
    fn saw_input(&self, bytes: &[u8]) -> bool {
        self.answered.lock().unwrap().feed(bytes).is_some()
    }

    fn answered_now(&self) -> Option<crate::colour_answer::Brightness> {
        self.answered.lock().unwrap().current()
    }

    /// Whether the program has DEC 2031 on now, `None` before its first
    /// `h`/`l` (decision 157's theme catch-up fix).
    fn scheme_report_now(&self) -> Option<bool> {
        self.scheme_report.lock().unwrap().current()
    }

    /// Its turn as its gated idle hooks said, if they did.
    fn hook_activity_now(&self) -> Option<&'static str> {
        self.hooks
            .idle
            .then(|| *self.hook_activity.lock().unwrap())
            .flatten()
    }

    /// 161-R1: the terminal notices queued for the next status post, and how
    /// many were dropped under the per-minute cap since the last one.
    fn pending_notices(&self) -> (Vec<SeqNotice>, u32) {
        self.notice_queue.pending()
    }

    fn ack_notices(&self, sent: usize, dropped: u32) {
        self.notice_queue.ack(sent, dropped);
    }

    /// 161-R1 fix 5: true once the reader has reached EOF for this session
    /// and it has not formally ended yet — `ended` is imminent.
    fn is_draining(&self) -> bool {
        self.draining.load(Ordering::SeqCst)
    }
}

/// A session's leader, and on an isolated host the uid it runs as: both
/// what its bridge and harness connections are checked against.
pub(crate) struct Leader {
    process: crate::platform::peer::Process,
    user: Option<u32>,
}

/// Types a Shell's line once it is ready (153-S3), through the session's
/// own writer, so it is ordered with what the person types. No Enter.
async fn type_when_ready(s: Arc<HostSession>, text: String) {
    let events = s.events.clone();
    let ended = events.clone();
    if crate::typed::ready(
        move || events.ring.lock().unwrap().end(),
        move || ended.ended.lock().unwrap().is_some(),
    )
    .await
    {
        tracing::info!(session = %s.id, bytes = text.len(), "typing the launch's line");
        let _ = s.input.send(text.into_bytes());
    }
}

impl Events {
    /// Starts redacting values the host delivered for this session, and
    /// releases held-back output once the stream goes idle.
    fn redact(self: &Arc<Self>, values: &[(&str, &[u8])]) {
        {
            let mut redactor = self.redactor.lock().unwrap();
            for (name, value) in values {
                redactor.add(name, value);
            }
        }
        if !self.redact_watch.swap(true, Ordering::SeqCst) {
            let events = self.clone();
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_millis(10));
                loop {
                    tick.tick().await;
                    let redactor = &mut *events.redactor.lock().unwrap();
                    let out = redactor.flush_if_idle(Instant::now());
                    if !out.is_empty() {
                        events.deliver(&out);
                    }
                    if events.ended.lock().unwrap().is_some() {
                        return;
                    }
                }
            });
        }
    }

    /// A text bound for the server (a result, what a child said, a denied
    /// command) with the session's delivered secrets cut out of it.
    fn scrub(&self, text: &str) -> String {
        self.redactor.lock().unwrap().scrub(text)
    }

    /// Releases what redaction was holding back, at the end of the output.
    fn flush_redacted(&self) {
        let mut redactor = self.redactor.lock().unwrap();
        let out = redactor.flush();
        if !out.is_empty() {
            self.deliver(&out);
        }
    }

    fn deliver(&self, bytes: &[u8]) {
        if let Some(program) = &self.program {
            // Before the ring: the reply is queued ahead of anything a client
            // could send for a query in these bytes.
            let payloads = {
                let mut title = self.title.lock().unwrap();
                title.feed(bytes);
                title.take_program()
            };
            program.take(payloads);
        } else if self.titles {
            self.title.lock().unwrap().feed(bytes);
        }
        // 161-R1: read regardless of `titles`/`program` — a notification is
        // never gated by whether title tracking is on.
        let notices = self.notice_parser.lock().unwrap().feed(bytes);
        self.notice_queue.push(notices, Instant::now());
        // Decision 157's theme catch-up fix: read regardless of
        // `titles`/`program`, like the notices above — a client attaching
        // later still learns the mode.
        self.scheme_report.lock().unwrap().feed(bytes);
        self.ring.lock().unwrap().append(bytes);
        self.wake.notify_one();
    }
}

impl SessionEvents for Events {
    fn output(&self, bytes: &[u8]) {
        // The lock is held through delivery so a flush never overtakes it.
        let mut redactor = self.redactor.lock().unwrap();
        if redactor.is_active() || redactor.has_tail() {
            let out = redactor.feed(bytes);
            if !out.is_empty() {
                self.deliver(&out);
            }
        } else {
            self.deliver(bytes);
        }
    }

    fn ended(&self, end: SessionEnd) {
        self.flush_redacted();
        *self.ended.lock().unwrap() = Some(end);
        self.gone.send_replace(true);
        self.wake.notify_one();
    }

    fn draining(&self) {
        self.flush_redacted();
        self.draining.store(true, Ordering::SeqCst);
        self.wake.notify_one();
    }

    fn leader(&self, leader: crate::platform::peer::Process, user: Option<u32>) {
        self.leader.send_replace(Some(Arc::new(Leader {
            process: leader,
            user,
        })));
    }

    fn child_workspace(&self, made: crate::isolation::ChildWorkspace) {
        *self.child.lock().unwrap() = Some(made);
    }
}

struct HostSession {
    id: String,
    /// The provider it runs, so a remove can refuse an agent in use (133-4).
    provider: String,
    session: Mutex<Box<dyn ProviderSession>>,
    events: Arc<Events>,
    /// The offset the server has acknowledged.
    sent: Mutex<u64>,
    /// `running`, posted once.
    running_sent: AtomicBool,
    /// Extra fields of that `running` report: the MCP servers the session
    /// skipped, and its plugins' local ones (decision 131a).
    start_report: serde_json::Value,
    /// The title last acknowledged by the server, and when it was posted.
    title_sent: Mutex<(Title, Option<std::time::Instant>)>,
    /// The agent's session id last acknowledged by the server.
    harness_sent: Mutex<Option<String>>,
    /// The permission prompt or usage limit last acknowledged by the
    /// server (134-9, 144b).
    attention_sent: Mutex<Option<&'static str>>,
    /// The hooks' turn last acknowledged by the server (144b).
    activity_sent: Mutex<Option<&'static str>>,
    /// The program's status last acknowledged by the server (decision 155).
    program_sent: Mutex<Option<crate::program_status::Report>>,
    /// The colour answer last acknowledged by the server (157g).
    answered_sent: Mutex<Option<crate::colour_answer::Brightness>>,
    /// The DEC 2031 mode last acknowledged by the server (decision 157's
    /// theme catch-up fix). `None` until the first post, so the first status
    /// always carries it, even `false`.
    scheme_report_sent: Mutex<Option<bool>>,
    /// Storm asked to park it (145e): its end is reported `parked` once
    /// its workspace is kept for a resume.
    parking: AtomicBool,
    /// Input, in order, for this session's writer task. A queue so the link
    /// never waits on a PTY, and one writer so keystrokes never reorder.
    input: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
}

/// Bridges listening for unsolicited messages, by `(session, connection id)`.
type Subscribers = HashMap<(String, String), Vec<tokio::sync::mpsc::Sender<serde_json::Value>>>;

/// `harness-session` handles: handle → (session, provider, its events).
type HarnessHandles = HashMap<String, (String, String, Arc<Events>)>;

/// Each session's leader, by session id, from before it is started.
type Leaders = HashMap<String, watch::Receiver<Option<Arc<Leader>>>>;

/// How long a connection waits for its session's leader while the session
/// is still starting: the agent can run a hook before `start` returns.
const LEADER_WAIT: Duration = Duration::from_secs(5);

/// How long an isolated start waits for the self-test still running.
const ISOLATION_WAIT: Duration = Duration::from_secs(90);

/// At most this many refusals a minute reach the server's audit (135-2).
const REFUSALS_PER_MINUTE: u32 = 30;
const REFUSAL_POST_TIMEOUT: Duration = Duration::from_secs(5);

/// The table that survives a restart: which sessions this host was running.
#[derive(Debug, Default, Serialize, Deserialize)]
struct SessionTable {
    sessions: Vec<String>,
}

pub struct Host {
    state_dir: PathBuf,
    config: RuntimeConfig,
    identity: HostConfig,
    key: HostKey,
    client: ServerClient,
    providers: Vec<Arc<dyn Provider>>,
    sessions: Mutex<HashMap<String, Arc<HostSession>>>,
    token: RwLock<Option<String>>,
    link_up: watch::Sender<bool>,
    /// Sessions found dead at boot, reported in the first `hello`.
    died: Mutex<Vec<String>>,
    last_cmd_seq: Mutex<u64>,
    /// An uploader saw the token refused: reconnect and re-authenticate.
    reauth: Notify,
    /// The MCP Gateway's session handles (decision 81f).
    handles: crate::mcp::Handles,
    /// Bridges listening for a session's unsolicited messages, by
    /// `(session, connection id)`.
    subscribers: Mutex<Subscribers>,
    harness_handles: Mutex<HarnessHandles>,
    /// The gated lists its sessions' hooks report from (134-9, 144b, 145c,
    /// 144c): the compiled ones, which are empty, or a test's.
    gates: Mutex<crate::harness::Gates>,
    /// Bridge identity (decision 135): whether connections are checked, and
    /// each session's leader to check them against.
    peer_identity: crate::peer_identity::Identity,
    leaders: Mutex<Leaders>,
    /// Refusals told to the server in the current minute; past
    /// [`REFUSALS_PER_MINUTE`] only the journal has them.
    refusals_reported: Mutex<(Instant, u32)>,
    /// Refused connections, for the tests to see what the audit line said.
    #[cfg(test)]
    refused: Mutex<Vec<(String, &'static str, &'static str)>>,
    /// Tests: what `credential_identity` says, whatever the host is.
    #[cfg(test)]
    credential_identity_forced: Mutex<Option<bool>>,
    opencode_settings: Option<serde_json::Value>,
    /// Set once by [`Host::shutdown`]: from then on nothing is posted, so an
    /// ending the shutdown caused never reaches the server as `stopped`.
    shutting_down: AtomicBool,
    /// Sessions whose start is in flight, with the commands that arrived for
    /// them meanwhile, in order. They are applied once the session exists.
    starting: Mutex<HashMap<String, Vec<Command>>>,
    /// The remote servers this host's agents' plugins declare (131g): the
    /// account-wide listing, refreshed in the background so a `hello` never
    /// waits on it, and what launches found (project-enabled plugins).
    plugin_inventory: Arc<Mutex<Vec<serde_json::Value>>>,
    launch_remote: Mutex<Vec<serde_json::Value>>,
    /// The agents' versions and Node's, probed in the background (133-3).
    agents: Arc<crate::agents::Inventory>,
    /// Whether each agent is signed in, probed in the background (153-S4).
    sign_in: Arc<crate::signin::Ledger>,
    /// Agents with a job running: one at a time each (133-4).
    agent_jobs: Mutex<std::collections::HashSet<String>>,
    /// With isolation on, the helper: agent installs run through it under
    /// the install identity (136g).
    isolation: Option<crate::isolation::Link>,
    /// Whether sessions here are isolated, as the self-test found (136j).
    isolation_status: Arc<crate::isolation::Status>,
    /// Each isolated session's own bridge socket's accept loop (136i).
    session_sockets: Mutex<HashMap<String, tokio::task::AbortHandle>>,
    /// Each session's own ssh-agent's accept loop (decision 165-3).
    #[cfg(unix)]
    ssh_agents: Mutex<HashMap<String, tokio::task::AbortHandle>>,
    /// Each session's own handle for `storm-runtime secret` (decision 165-4):
    /// every session has one, whatever its agent.
    secret_handles: Mutex<HashMap<String, (String, Arc<Events>)>>,
    /// Each session's loopback HTTP broker (decision 165-6).
    http_brokers: Mutex<HashMap<String, tokio::task::AbortHandle>>,
    /// Each live spawned child's own workspace directory (137-1), reported
    /// in `workspace_paths` under the name its record has (137-2).
    child_paths: Mutex<HashMap<String, PathBuf>>,
    /// OSC 7501 parse failures across this process's sessions (decision
    /// 155): once open, new sessions are not answered until a restart.
    program_breaker: Arc<crate::program_status::Breaker>,
    /// This process's log ring (decision 162c): the same `Ring` the tracing
    /// layer installed at startup writes into, so `diag` reads what
    /// actually happened, not a second, unwritten copy.
    ring: storm_diag::Ring,
}

/// At most this many remote plugin servers in one inventory.
const PLUGIN_REMOTE_MAX: usize = 200;

/// How long a shutdown waits for its sessions beyond their two graces (the
/// group's, then any stragglers' in the session): output drains and the
/// waiter reaps them. With the 5 s default that is 13 s, inside launchd's
/// `ExitTimeOut` (20 s) and systemd's `TimeoutStopSec` (90 s).
const SHUTDOWN_DRAIN: Duration = Duration::from_secs(3);

impl Host {
    /// As [`Host::new_with_ring`], with a ring of its own rather than the
    /// one the running process's tracing layer writes into — right for a
    /// test, wrong for `serve`, which must thread through the real one
    /// (decision 162c: no second, unwritten ring).
    pub fn new(state_dir: &Path, config: RuntimeConfig) -> Result<Arc<Self>> {
        Self::new_with_ring(state_dir, config, storm_diag::Ring::default())
    }

    pub fn new_with_ring(
        state_dir: &Path,
        config: RuntimeConfig,
        ring: storm_diag::Ring,
    ) -> Result<Arc<Self>> {
        let managed = crate::agents::managed_bin(state_dir);
        for recipe in &crate::install::RECIPES {
            crate::install::link_aliases(state_dir, recipe);
        }
        // 136a: with isolation on, every session goes through the helper. A
        // host that has none (not Linux, not the packaged state directory)
        // keeps providers that cannot isolate, and so starts nothing.
        let on = config.isolated();
        let status = Arc::new(crate::isolation::Status::new(on, cfg!(target_os = "linux")));
        let link = on
            .then(|| crate::isolation::Link::installed(state_dir, status.clone()))
            .flatten();
        let providers = match &link {
            Some(link) => config.providers_isolated(&managed, link.clone())?,
            None => config.providers_with(&managed)?,
        };
        Self::with_providers(state_dir, config, providers, link, ring)
    }

    fn with_providers(
        state_dir: &Path,
        config: RuntimeConfig,
        providers: Vec<Arc<dyn Provider>>,
        isolation: Option<crate::isolation::Link>,
        ring: storm_diag::Ring,
    ) -> Result<Arc<Self>> {
        let identity = HostConfig::load(state_dir)?;
        let key = HostKey::load(state_dir, &identity.key_id)?;
        let client = ServerClient::for_host(&identity)?;
        let opencode_settings = config.opencode_settings();
        // Every session directory belongs to a session that died with the
        // previous process: its handle is gone, so its bridge config is too.
        let _ = std::fs::remove_dir_all(state_dir.join(crate::mcp::SESSIONS_DIR));
        crate::codex::forget_all(&crate::codex::home(state_dir));
        // Every session the table lists died with the previous process.
        let died = read_table(state_dir).sessions;
        if !died.is_empty() {
            tracing::warn!(
                sessions = died.len(),
                "sessions from before this restart are gone; reporting them as host_restart"
            );
            // The service's control group or account sweep ends these (AM37).
            if !crate::platform::is_service_context() {
                let ended = end_survivors(&died);
                if ended > 0 {
                    tracing::info!(ended, "ended what those sessions left running");
                }
            }
        }
        let isolation_status = match &isolation {
            Some(link) => link.status(),
            None => Arc::new(crate::isolation::Status::new(config.isolated(), false)),
        };
        Ok(Arc::new(Self {
            state_dir: state_dir.to_path_buf(),
            config,
            identity,
            key,
            client,
            providers,
            sessions: Mutex::new(HashMap::new()),
            token: RwLock::new(None),
            link_up: watch::channel(false).0,
            died: Mutex::new(died),
            last_cmd_seq: Mutex::new(0),
            reauth: Notify::new(),
            handles: crate::mcp::Handles::default(),
            subscribers: Mutex::new(HashMap::new()),
            harness_handles: Mutex::new(HashMap::new()),
            gates: Mutex::new(crate::harness::Gates::COMPILED),
            peer_identity: crate::peer_identity::Identity::detect(),
            leaders: Mutex::new(HashMap::new()),
            isolation_status,
            session_sockets: Mutex::new(HashMap::new()),
            #[cfg(unix)]
            ssh_agents: Mutex::new(HashMap::new()),
            secret_handles: Mutex::new(HashMap::new()),
            http_brokers: Mutex::new(HashMap::new()),
            child_paths: Mutex::new(HashMap::new()),
            refusals_reported: Mutex::new((Instant::now(), 0)),
            #[cfg(test)]
            refused: Mutex::new(Vec::new()),
            #[cfg(test)]
            credential_identity_forced: Mutex::new(None),
            opencode_settings,
            shutting_down: AtomicBool::new(false),
            starting: Mutex::new(HashMap::new()),
            plugin_inventory: Arc::new(Mutex::new(Vec::new())),
            launch_remote: Mutex::new(Vec::new()),
            agents: Arc::default(),
            sign_in: Arc::default(),
            agent_jobs: Mutex::default(),
            isolation,
            program_breaker: Arc::default(),
            ring,
        }))
    }

    /// What this host offers, once, at start: the line to read first when a
    /// provider shows as missing in the app.
    pub fn log_inventory(&self) {
        tracing::info!(
            host = %self.identity.host_id,
            server = %self.identity.server_url,
            max_sessions = self.config.max_sessions,
            "identity"
        );
        for p in &self.providers {
            tracing::info!(
                provider = p.id().as_str(),
                kind = p.kind().as_str(),
                available = p.available() == Availability::Available,
                "provider"
            );
        }
        let identity = self.peer_identity.report();
        tracing::info!(
            state = identity.state.as_str(),
            mechanism = identity.mechanism,
            reason = identity.reason,
            "bridge identity"
        );
        let isolation = self.isolation_status.report();
        tracing::info!(
            state = isolation.state.as_str(),
            mechanism = isolation.mechanism,
            reason = isolation.reason,
            "session isolation"
        );
        for root in &self.config.workspace_roots {
            tracing::info!(root = %root.display(), "workspace root");
        }
        tracing::info!(
            workspaces = list_workspaces(&self.config.workspace_roots).len(),
            "workspaces"
        );
    }

    /// Each listed workspace's directory, and each live child's own under
    /// the name the server records it by (`children/<id>`, 134-5).
    fn workspace_paths(&self, names: &[String]) -> HashMap<String, String> {
        let mut paths = workspace_paths(&self.config.workspace_roots, names);
        for (child, dir) in self.child_paths.lock().unwrap().iter() {
            paths.insert(format!("children/{child}"), dir.display().to_string());
        }
        paths
    }

    fn capabilities(&self) -> serde_json::Value {
        let providers: Vec<_> = self
            .providers
            .iter()
            .map(|p| {
                let mut cap = json!({
                    "id": p.id().as_str(),
                    "kind": p.kind().as_str(),
                    "interactions": p.interactions().iter().map(|i| i.as_str()).collect::<Vec<_>>(),
                    "available": p.available() == Availability::Available,
                });
                // Whether a session can have Storm's MCP (decision 130a). Said
                // only for a built-in: the server keeps its older behaviour
                // for an id this host knows nothing about.
                if let Some(mcp) = crate::profile::supports_mcp(p.id().as_str()) {
                    cap["mcp"] = json!(mcp);
                }
                self.agent_caps(p.as_ref(), &mut cap);
                cap
            })
            .collect();
        let workspaces = list_workspaces(&self.config.workspace_roots);
        let workspace_paths = self.workspace_paths(&workspaces);
        let mut caps = json!({
            "version": env!("CARGO_PKG_VERSION"),
            "providers": providers,
            "workspaces": workspaces,
            "workspace_paths": workspace_paths,
            // Where a workspace goes, so an empty host can say where to put
            // one.
            "workspace_roots": self
                .config
                .workspace_roots
                .iter()
                .map(|r| r.display().to_string())
                .collect::<Vec<_>>(),
            "max_sessions": self.config.max_sessions,
            // This host runs `storm-runtime mcp-bridge` (spec §6). A host
            // that does not say so gets no grants.
            "mcp_bridge": true,
            // It posts `/v1/runtime/heartbeat` while linked (B-1), so the
            // server may drop a link it has gone silent on.
            "heartbeat": true,
            // It stages pasted images (`terminal.image`, 85e), so the server
            // may send it one instead of refusing the paste.
            "images": true,
            // It installs, updates and removes agent CLIs (`agent.install`,
            // decision 133-4).
            "agent_install": true,
            // It makes a workspace a person names (`workspace.create`,
            // decision 141c).
            "workspace_create": true,
            // It types a Shell's `typed_input` once the shell is ready
            // (153-S3).
            "typed_input": true,
            // It answers `diag` with its live ring (decision 162-2). An
            // old host does not say, and is never asked.
            "diag": true,
            // The providers whose sessions it can resume (decision 89). A
            // host without this would start a resume as a new conversation.
            "resume": self
                .providers
                .iter()
                .map(|p| p.id().as_str())
                .filter(|id| crate::profile::resumable(id))
                .collect::<Vec<_>>(),
            // It pulls a synced login for a session whose `start` names one,
            // and fails the start if it cannot (AM69).
            "provider_credentials": [crate::credential::KIND],
            // Remote servers its agents' plugins declare, for the app's
            // suggestions (131g); never a header or env value.
            "plugin_mcp_remote": self.plugin_remote(),
            // Whether bridge and harness connections are bound to their
            // session (decision 135d). A host without it is `old_host`.
            "identity": self.peer_identity.report().to_json(),
            // Whether each session runs as its own identity, from the
            // self-test (decision 136j). A host without it is `old_host`.
            "isolation": self.isolation_status.report().to_json(),
            // Who its processes run as and the isolation it is set to
            // (decision 151): status only, never derived from `identity`.
            "execution": {
                "account": crate::platform::current_account(),
                "isolation": self.config.isolation.as_str(),
            },
        });
        // It serves a session its own ssh-agent whose keys the server holds
        // (decision 165-3). Unix only: no capability is said elsewhere.
        #[cfg(unix)]
        {
            let mut kinds = vec![crate::credential::SSH];
            kinds.extend(crate::secret::capabilities());
            // Its sessions' loopback is its own: an isolated session has a
            // network namespace the broker's port is not in.
            if !self.config.isolated() {
                kinds.push(crate::credential::HTTP);
            }
            caps["credentials"] = json!(kinds);
        }
        // It carries `child.workspace` to the helper (decision 137-3). Only
        // an isolated host has child workspaces; every other host's bytes
        // are unchanged.
        if self.isolation.is_some() {
            caps["child_workspaces"] = json!(true);
        }
        caps
    }

    /// One `child.workspace` command (decision 137e, 137g): the helper's
    /// answer, or its refusal's code, posted back for the person who asked.
    /// The host decides nothing: the helper checks every field.
    async fn child_workspace(
        self: Arc<Self>,
        request: String,
        op: ChildOp,
        child: Option<String>,
        parent: Option<String>,
        target: Option<String>,
    ) {
        let request_ok = request.len() <= 64
            && request.starts_with("cwr_")
            && request[4..].chars().all(|c| c.is_ascii_alphanumeric());
        if !request_ok {
            tracing::warn!(request = %request, "child workspace: a malformed request id, ignored");
            return;
        }
        let report = format!("/v1/runtime/children/{request}");
        let Some(link) = self.isolation.clone() else {
            let _ = self
                .post(&report, &json!({ "refused": "isolation_off" }))
                .await;
            return;
        };
        let answered = tokio::task::spawn_blocking(move || {
            let child = child.unwrap_or_default();
            match op {
                ChildOp::List => link.child_list(),
                ChildOp::Export => link.child_export(&child),
                ChildOp::Import => link.child_import(
                    &child,
                    parent.as_deref().unwrap_or_default(),
                    target.as_deref().unwrap_or_default(),
                ),
                ChildOp::Dispose => link.child_dispose(&child),
            }
        })
        .await;
        let body = match answered {
            Ok(Ok(answer)) => json!({ "answer": answer }),
            Ok(Err(e)) => match crate::isolation::refusal(&e) {
                Some(code) => json!({ "refused": code }),
                None => {
                    tracing::warn!(error = %e, "child workspace: the helper did not answer");
                    json!({ "refused": "helper" })
                }
            },
            Err(e) => {
                tracing::error!(error = %e, "child workspace: the call panicked");
                json!({ "refused": "failed" })
            }
        };
        if let Err(e) = self.post(&report, &body).await {
            tracing::warn!(error = %e, "child workspace: could not post the answer");
        }
    }

    /// One `workspace.create` (decision 141c): the folder is made, a fresh
    /// inventory names it, and only then is the answer posted, so the app's
    /// next look finds it. On an isolated host the helper converts it when a
    /// session first starts there (136-2), as for any workspace made since
    /// `on`.
    async fn create_workspace(self: Arc<Self>, request: String, name: String, git: bool) {
        let request_ok = request.len() <= 64
            && request.starts_with("wsr_")
            && request[4..].chars().all(|c| c.is_ascii_alphanumeric());
        if !request_ok {
            tracing::warn!(request = %request, "new workspace: a malformed request id, ignored");
            return;
        }
        let roots = self.config.workspace_roots.clone();
        let made = tokio::task::spawn_blocking(move || {
            crate::config::create_workspace(&roots, &name, git)
        })
        .await;
        let body = match made {
            Ok(Ok(name)) => {
                tracing::info!(git, "workspace created");
                if let Err(e) = self
                    .post("/v1/runtime/inventory", &self.capabilities())
                    .await
                {
                    tracing::warn!(error = %e, "new workspace: could not post the inventory");
                }
                json!({ "answer": { "name": name } })
            }
            Ok(Err(code)) => {
                tracing::info!(code, "new workspace refused");
                json!({ "refused": code })
            }
            Err(e) => {
                tracing::error!(error = %e, "new workspace: the call panicked");
                json!({ "refused": "failed" })
            }
        };
        let report = format!("/v1/runtime/workspaces/{request}");
        if let Err(e) = self.post(&report, &body).await {
            tracing::warn!(error = %e, "new workspace: could not post the answer");
        }
    }

    /// One `diag` (decision 162-2, 162c): this host's live bundle, from its
    /// own ring, never the CLI's disk-tail path. Answered once.
    async fn diag(self: Arc<Self>, request_id: String) {
        let request_ok = request_id.len() <= 64
            && request_id.starts_with("dgr_")
            && request_id[4..].chars().all(|c| c.is_ascii_alphanumeric());
        if !request_ok {
            tracing::warn!(request_id = %request_id, "diag: a malformed request id, ignored");
            return;
        }
        let diag = storm_diag::Diag::new("storm-runtime", env!("CARGO_PKG_VERSION"))
            .with_runtime(storm_diag::RuntimeDiag {
                execution_profile: self.config.isolation.as_str().to_string(),
                enrolled: true,
                online: true,
            })
            .with_logs(self.ring.tail(crate::diag::DEFAULT_LOG_LINES));
        let body = json!({ "request_id": request_id, "diag": diag });
        if let Err(e) = self.post("/v1/runtime/diag", &body).await {
            tracing::warn!(error = %e, "diag: could not post the bundle");
        }
    }

    /// An installable agent's version, where it came from, and whether this
    /// host could install it now (133-3). Nothing for any other provider.
    fn agent_caps(&self, p: &dyn Provider, cap: &mut serde_json::Value) {
        let id = p.id().as_str();
        if !crate::agents::MANAGEABLE.contains(&id) {
            return;
        }
        if let Some(binary) = p.resolved() {
            cap["source"] = json!(crate::agents::source(&binary, &self.state_dir));
            if let Some(version) = self.agents.version(id) {
                cap["version"] = json!(version);
            }
        }
        if let Some(latest) = self.agents.latest(id) {
            cap["latest"] = json!(latest);
        }
        if let Some(signed_in) = self.sign_in.get(id).wire() {
            cap["signed_in"] = json!(signed_in);
        }
        if !crate::install::verified(id) {
            cap["checksum_verified"] = json!(false);
        }
        let enabled = self.config.agent_install == crate::config::AgentInstall::On;
        match crate::agents::install_blocked(id, enabled, self.agents.node_major()) {
            None => cap["installable"] = json!(true),
            Some(reason) => {
                cap["installable"] = json!(false);
                cap["install_blocked"] = json!(reason);
            }
        }
    }

    /// Runs one `agent.install` job (133-4) and reports its steps and result
    /// on `/v1/runtime/agents/jobs/<job>`, then a fresh inventory.
    async fn agent_job(self: Arc<Self>, job: String, agent: String, op: crate::install::Op) {
        use crate::install::{Failure, Op};
        let job_ok = job.len() <= 64
            && job.starts_with("agj_")
            && job[4..].chars().all(|c| c.is_ascii_alphanumeric());
        if !job_ok {
            tracing::warn!(job = %job, "agent job: a malformed job id, ignored");
            return;
        }
        let report = format!("/v1/runtime/agents/jobs/{job}");
        let enabled = self.config.agent_install == crate::config::AgentInstall::On;
        let refused = if crate::install::recipe(&agent).is_none() {
            Some(Failure::Unknown)
        } else if let (false, _) | (_, Op::Install | Op::Update) = (enabled, op)
            && let Some(reason) =
                crate::agents::install_blocked(&agent, enabled, self.agents.node_major())
        {
            Some(Failure::Blocked(reason))
        } else if op == Op::Remove
            && self
                .sessions
                .lock()
                .unwrap()
                .values()
                .any(|s| s.provider == agent && s.events.ended.lock().unwrap().is_none())
        {
            Some(Failure::InUse)
        } else if !self.agent_jobs.lock().unwrap().insert(agent.clone()) {
            Some(Failure::Busy)
        } else {
            None
        };
        if let Some(failure) = refused {
            let _ = self
                .post(&report, &json!({ "failed": failure.code() }))
                .await;
            return;
        }
        self.run_job(job, agent, op).await;
    }

    /// Runs a job that passed its checks and holds its agent's slot in
    /// `agent_jobs`, which it releases.
    async fn run_job(self: Arc<Self>, job: String, agent: String, op: crate::install::Op) {
        use crate::install::Failure;
        let report = format!("/v1/runtime/agents/jobs/{job}");
        tracing::info!(agent = %agent, ?op, "agent job started");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<&'static str>();
        let poster = {
            let host = self.clone();
            let report = report.clone();
            tokio::spawn(async move {
                while let Some(step) = rx.recv().await {
                    let _ = host.post(&report, &json!({ "step": step })).await;
                }
            })
        };
        let path = self
            .config
            .search_path_with(&crate::agents::managed_bin(&self.state_dir))
            .ok();
        let step = move |s: &'static str| {
            let _ = tx.send(s);
        };
        let result = match (&self.isolation, self.config.isolation) {
            // 136g: never this account; the helper runs it as the install
            // identity, from the same recipes.
            (link, crate::config::Isolation::PerSession) => {
                step("Installing");
                self.isolated_job(link.clone(), &agent, op).await
            }
            (_, crate::config::Isolation::Off) => tokio::time::timeout(
                Duration::from_secs(600),
                crate::install::run(&self.state_dir, &agent, op, path, &step),
            )
            .await
            .unwrap_or(Err(Failure::Timeout)),
        };
        drop(step);
        let _ = poster.await;
        self.agent_jobs.lock().unwrap().remove(&agent);
        let body = match &result {
            Ok(version) => json!({ "done": { "version": version } }),
            Err(failure) => {
                tracing::warn!(agent = %agent, code = failure.code(), "agent job failed");
                json!({ "failed": failure.code() })
            }
        };
        let _ = self.post(&report, &body).await;
        if op == crate::install::Op::Update {
            self.agents.record_update(&agent, result.is_ok());
        }
        self.probe_agents();
        self.probe_sign_in(true);
    }

    async fn isolated_job(
        &self,
        link: Option<crate::isolation::Link>,
        agent: &str,
        op: crate::install::Op,
    ) -> Result<Option<String>, crate::install::Failure> {
        use crate::install::Failure;
        let Some(link) = link else {
            tracing::warn!(
                agent,
                "agent job: isolation is on and this host has no helper"
            );
            return Err(Failure::Blocked("isolation_unavailable"));
        };
        let (agent, action) = (agent.to_string(), op.name());
        let answer = tokio::task::spawn_blocking(move || link.agent_job(&agent, action))
            .await
            .map_err(|_| Failure::Blocked("isolation_unavailable"))?;
        match answer {
            Ok(Ok(version)) => Ok(version),
            Ok(Err(code)) => Err(Failure::from_code(&code)),
            Err(e) => {
                tracing::warn!(error = %e, "agent job: the isolation helper did not run it");
                Err(Failure::Blocked("isolation_unavailable"))
            }
        }
    }

    /// Once a day, from a random point in the first hour (133-5): learns
    /// each managed agent's newest version and, with `agent_updates =
    /// "auto"`, updates one that is behind while none of its sessions runs.
    async fn auto_updates(self: Arc<Self>) {
        let first = Duration::from_secs(rand::random_range(300..3600));
        tokio::time::sleep(first).await;
        loop {
            if *self.link_up.borrow() {
                self.clone().check_updates().await;
            }
            tokio::time::sleep(AUTO_UPDATE_EVERY).await;
        }
    }

    async fn check_updates(self: Arc<Self>) {
        let auto = self.config.agent_updates == crate::config::AgentUpdates::Auto
            && self.config.agent_install == crate::config::AgentInstall::On;
        let mut changed = false;
        for agent in crate::agents::MANAGEABLE {
            if crate::install::managed_target(&self.state_dir, agent).is_none() {
                continue;
            }
            let Ok(latest) = crate::install::latest(agent).await else {
                continue;
            };
            changed |= self.agents.set_latest(agent, &latest);
            let behind = self.agents.version(agent).is_some_and(|v| v != latest);
            let in_use = self
                .sessions
                .lock()
                .unwrap()
                .values()
                .any(|s| s.provider == agent && s.events.ended.lock().unwrap().is_none());
            if !auto || !behind || in_use || !self.agents.may_auto_update(agent) {
                continue;
            }
            if !self.agent_jobs.lock().unwrap().insert(agent.to_string()) {
                continue;
            }
            // The server creates the job, so an automatic update is audited and
            // shown like one started from the app.
            let created = self
                .post_for_response(
                    "/v1/runtime/agents/jobs",
                    &json!({ "agent": agent, "op": "update", "auto": true }),
                    None,
                )
                .await;
            let job = match created {
                Ok(r) if r.status().is_success() => r
                    .json::<serde_json::Value>()
                    .await
                    .ok()
                    .and_then(|v| v["job"].as_str().map(str::to_owned)),
                _ => None,
            };
            match job {
                Some(job) => {
                    self.clone()
                        .run_job(job, agent.to_string(), crate::install::Op::Update)
                        .await
                }
                None => {
                    self.agent_jobs.lock().unwrap().remove(agent);
                }
            }
        }
        if changed {
            let _ = self
                .post("/v1/runtime/inventory", &self.capabilities())
                .await;
        }
    }

    /// Probes the agents' binaries and Node in the background, and sends the
    /// server a fresh inventory when what the host reports changed.
    fn probe_agents(self: &Arc<Self>) {
        let agents: Vec<(String, Option<PathBuf>)> = self
            .providers
            .iter()
            .filter(|p| crate::agents::MANAGEABLE.contains(&p.id().as_str()))
            .map(|p| (p.id().as_str().to_string(), p.resolved()))
            .collect();
        let path = self
            .config
            .search_path_with(&crate::agents::managed_bin(&self.state_dir))
            .ok();
        let host = self.clone();
        tokio::spawn(async move {
            let inventory = host.agents.clone();
            let changed =
                tokio::task::spawn_blocking(move || inventory.refresh(&agents, path.as_deref()))
                    .await
                    .unwrap_or(false);
            if changed && *host.link_up.borrow() {
                let _ = host
                    .post("/v1/runtime/inventory", &host.capabilities())
                    .await;
            }
        });
    }

    /// Looks whether each agent is signed in (153-S4), in the background,
    /// and sends a fresh inventory when that changed. Unless `force`, not
    /// within [`SIGN_IN_MIN`] of the last look.
    ///
    /// Not on a per-session host: each session there runs as its own user,
    /// signed in only by 136f's paths, which the host account's CLIs cannot
    /// show. Every agent there is unknown, and no CLI runs.
    fn probe_sign_in(self: &Arc<Self>, force: bool) {
        if self.config.isolated() || !self.sign_in.begin(force, SIGN_IN_MIN) {
            return;
        }
        let codex_home = self.codex_home().ok();
        let probes: Vec<_> = self
            .providers
            .iter()
            .filter(|p| crate::agents::MANAGEABLE.contains(&p.id().as_str()))
            .map(|p| {
                let id = p.id().as_str().to_string();
                let mut command = p.helper_command();
                if let (Some(command), Some(home), "codex") =
                    (command.as_mut(), &codex_home, id.as_str())
                {
                    command.env(crate::codex::HOME_ENV, home.path());
                }
                (id, command, p.env_names())
            })
            .collect();
        let host = self.clone();
        tokio::spawn(async move {
            let found = tokio::task::spawn_blocking(move || {
                let daemon: Vec<_> = std::env::vars_os().collect();
                let store = crate::signin::opencode_store();
                probes
                    .into_iter()
                    .map(|(agent, command, env)| {
                        let env = crate::signin::present(daemon.iter().cloned(), &env);
                        let state = crate::signin::probe(crate::signin::Probe {
                            agent: &agent,
                            command,
                            env: &env,
                            opencode_store: store.as_deref(),
                            deadline: crate::signin::DEADLINE,
                        });
                        tracing::debug!(agent = %agent, state = state.as_str(), "agent sign-in");
                        (agent, state)
                    })
                    .collect()
            })
            .await;
            let Ok(found) = found else { return };
            if host.sign_in.record(found) && *host.link_up.borrow() {
                let _ = host
                    .post("/v1/runtime/inventory", &host.capabilities())
                    .await;
            }
        });
    }

    /// Every [`SIGN_IN_EVERY`] while linked (153-S4).
    async fn sign_in_checks(self: Arc<Self>) {
        loop {
            tokio::time::sleep(SIGN_IN_EVERY).await;
            if *self.link_up.borrow() {
                self.probe_sign_in(true);
            }
        }
    }

    fn plugin_remote(&self) -> Vec<serde_json::Value> {
        let listed = self.plugin_inventory.lock().unwrap().clone();
        let launched = self.launch_remote.lock().unwrap().clone();
        let mut out: Vec<serde_json::Value> = Vec::new();
        for e in listed.into_iter().chain(launched) {
            let same = |o: &serde_json::Value| {
                ["agent", "plugin", "server", "url"]
                    .iter()
                    .all(|k| o[k] == e[k])
            };
            if out.len() < PLUGIN_REMOTE_MAX && !out.iter().any(same) {
                out.push(e);
            }
        }
        out
    }

    /// Lists the account's plugins again in the background; the next
    /// inventory carries the result.
    fn refresh_plugin_inventory(&self) {
        use crate::profile::Mcp;
        let mcp_of =
            |p: &Arc<dyn Provider>| crate::profile::get(p.id().as_str()).and_then(|p| p.mcp);
        let claude: Vec<_> = self
            .providers
            .iter()
            .filter(|p| {
                mcp_of(p) == Some(Mcp::ClaudeCode) && p.available() == Availability::Available
            })
            .filter_map(|p| p.helper_command())
            .collect();
        let codex = self
            .providers
            .iter()
            .any(|p| mcp_of(p) == Some(Mcp::Codex))
            .then(|| self.codex_home().ok())
            .flatten()
            .map(|home| home.path().to_path_buf());
        if claude.is_empty() && codex.is_none() {
            return;
        }
        let dir = self.state_dir.clone();
        let slot = self.plugin_inventory.clone();
        tokio::task::spawn_blocking(move || {
            let mut out = Vec::new();
            for helper in claude {
                out.extend(crate::plugins::inventory(helper, &dir));
            }
            if let Some(home) = codex {
                out.extend(crate::codex::remote_inventory(&home));
            }
            *slot.lock().unwrap() = out;
        });
    }

    fn write_table(&self) {
        let table = SessionTable {
            sessions: self.sessions.lock().unwrap().keys().cloned().collect(),
        };
        let path = self.state_dir.join(SESSIONS_FILE);
        let result = crate::fsutil::write_atomic(
            &path,
            &serde_json::to_vec(&table).unwrap_or_default(),
            crate::fsutil::Access::Default,
        );
        if let Err(e) = result {
            tracing::error!(error = %e, "could not write {}", path.display());
        }
    }

    async fn post(&self, path: &str, body: &serde_json::Value) -> Result<reqwest::StatusCode> {
        Ok(self.post_for_response(path, body, None).await?.status())
    }

    /// A POST on the host token. A `401` wakes re-authentication, whoever
    /// made the call: the token is the link's, not the caller's.
    async fn post_for_response(
        &self,
        path: &str,
        body: &(impl serde::Serialize + ?Sized),
        timeout: Option<Duration>,
    ) -> Result<reqwest::Response> {
        self.post_as(path, body, timeout, None).await
    }

    /// A post that says whether this host can prove who connects to a
    /// session's socket (the server serves workspace-scoped credentials only
    /// then).
    #[cfg(unix)]
    async fn post_with_identity(
        &self,
        path: &str,
        body: &(impl serde::Serialize + ?Sized),
        timeout: Option<Duration>,
        identity: &str,
    ) -> Result<reqwest::Response> {
        self.post_as(path, body, timeout, Some(identity)).await
    }

    async fn post_as(
        &self,
        path: &str,
        body: &(impl serde::Serialize + ?Sized),
        timeout: Option<Duration>,
        identity: Option<&str>,
    ) -> Result<reqwest::Response> {
        if self.shutting_down.load(Ordering::SeqCst) {
            bail!("shutting down");
        }
        let token = self
            .token
            .read()
            .await
            .clone()
            .ok_or_else(|| anyhow!("no token yet"))?;
        let mut request = self
            .client
            .http()
            .post(format!("{}{path}", self.client.base()))
            .bearer_auth(token)
            .json(body);
        if let Some(identity) = identity {
            request = request.header(crate::secret::IDENTITY_HEADER, identity);
        }
        if let Some(timeout) = timeout {
            request = request.timeout(timeout);
        }
        let response = request.send().await?;
        if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            self.reauth.notify_one();
        }
        Ok(response)
    }

    /// Runs until revoked. Returns the refusal that ended it.
    pub async fn run(self: Arc<Self>) -> Result<()> {
        let listener = self.bind_socket()?;
        tokio::spawn(self.clone().serve_socket(listener, None));
        tokio::spawn(self.clone().auto_updates());
        tokio::spawn(self.clone().sign_in_checks());
        tokio::spawn(self.clone().report_isolation_changes());
        if self.isolation_status.pending() {
            tokio::spawn(self.clone().isolation_self_test());
        }
        let mut backoff = Duration::from_secs(1);
        loop {
            match self.clone().connect_once().await {
                Ok(()) => backoff = Duration::from_secs(1),
                Err(e) if e.downcast_ref::<Refused>().is_some() => {
                    tracing::error!(
                        "this host's key was refused: ending every session (freeze §5.6)"
                    );
                    self.end_all();
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    // AM36: the identity is dead. Under launchd its absence is
                    // what stops the job being restarted.
                    if let Err(r) = HostConfig::mark_revoked(&self.state_dir) {
                        tracing::error!(error = %format!("{r:#}"), "could not mark the host revoked");
                    }
                    return Err(e);
                }
                Err(e) => tracing::warn!(error = %format!("{e:#}"), "link down"),
            }
            self.link_up.send_replace(false);
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(Duration::from_secs(60));
        }
    }

    /// Runs the isolation self-test (136j) once one may run, and records
    /// what it found.
    async fn isolation_self_test(self: Arc<Self>) {
        let Some(link) = self.isolation.clone() else {
            return;
        };
        if !self.isolation_status.may_test() {
            return;
        }
        tracing::info!("isolation self-test: two probe sessions");
        let outcome = tokio::task::spawn_blocking(move || link.self_test())
            .await
            .unwrap_or(Err("self_test"));
        match outcome {
            Ok(()) => tracing::info!("isolation self-test passed: sessions are isolated"),
            Err(reason) => tracing::error!(
                reason,
                "isolation self-test did not pass: new sessions are refused"
            ),
        }
        self.isolation_status.settle(outcome);
    }

    /// Every change to isolation's state reaches the server at once (136j).
    async fn report_isolation_changes(self: Arc<Self>) {
        let mut changes = self.isolation_status.subscribe();
        while changes.changed().await.is_ok() {
            if *self.link_up.borrow() {
                let _ = self
                    .post("/v1/runtime/inventory", &self.capabilities())
                    .await;
            }
        }
    }

    /// On an isolated host, whether a session may start (136j): only once
    /// the self-test has passed. One still running is waited for; one that
    /// failed is tried again, at most once a minute.
    async fn isolation_ready(self: &Arc<Self>) -> Result<(), &'static str> {
        let status = &self.isolation_status;
        let deadline = Instant::now() + ISOLATION_WAIT;
        while status.pending() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if !status.verified() && !status.pending() {
            self.clone().isolation_self_test().await;
        }
        if status.verified() {
            return Ok(());
        }
        Err(status.report().reason.unwrap_or("unavailable"))
    }

    /// The orderly end of the host (AM37): every session's process group gets
    /// SIGHUP, then SIGKILL after the grace; then this waits, bounded, until
    /// each has drained and been reaped. Endings are not posted and
    /// `sessions.json` is left as it is (§13: `host_restart` on the next
    /// `hello`). The caller drops the link by dropping [`Host::run`].
    pub async fn shutdown(&self, grace: Duration) {
        self.shutting_down.store(true, Ordering::SeqCst);
        let sessions: Vec<Arc<HostSession>> =
            self.sessions.lock().unwrap().values().cloned().collect();
        if sessions.is_empty() {
            return;
        }
        tracing::info!(
            sessions = sessions.len(),
            "shutting down: ending every session"
        );
        for s in &sessions {
            s.session.lock().unwrap().stop(grace);
        }
        let deadline = tokio::time::Instant::now() + grace * 2 + SHUTDOWN_DRAIN;
        for s in &sessions {
            while s.events.ended.lock().unwrap().is_none() {
                if tokio::time::Instant::now() >= deadline {
                    tracing::warn!(session = %s.id, "did not end within the shutdown deadline");
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }

    fn end_all(&self) {
        for session in self.sessions.lock().unwrap().values() {
            session
                .session
                .lock()
                .unwrap()
                .stop(Duration::from_millis(200));
        }
    }

    async fn connect_once(self: Arc<Self>) -> Result<()> {
        self.client.verify_server().await?;
        let token = self
            .client
            .authenticate(&self.identity.host_id, &self.key)
            .await?;
        *self.token.write().await = Some(token.token.clone());

        let response = self
            .client
            .http()
            .get(format!("{}/v1/runtime/link", self.client.base()))
            .bearer_auth(&token.token)
            .header("accept", "text/event-stream")
            // The command stream is long-lived; only the connect is bounded.
            .timeout(Duration::from_secs(60 * 60 * 24 * 365))
            .send()
            .await
            .context("opening the link")?
            .error_for_status()
            .context("the server refused the link")?;
        let mut stream = response.bytes_stream();

        self.hello().await?;
        self.link_up.send_replace(true);
        self.probe_agents();
        self.probe_sign_in(false);
        tracing::info!(host = %self.identity.host_id, "link up");
        for session in self.sessions.lock().unwrap().values() {
            session.events.wake.notify_one();
        }

        // The heartbeat: a `409` means the server has dropped this link.
        let relink = Arc::new(Notify::new());
        let _heartbeat = {
            let (host, relink) = (self.clone(), relink.clone());
            AbortOnDrop(tokio::spawn(async move {
                let mut tick = tokio::time::interval(HEARTBEAT);
                tick.tick().await;
                loop {
                    tick.tick().await;
                    let sent = host
                        .post_for_response("/v1/runtime/heartbeat", &json!({}), Some(HEARTBEAT))
                        .await;
                    if let Ok(r) = sent
                        && r.status() == reqwest::StatusCode::CONFLICT
                    {
                        relink.notify_one();
                        return;
                    }
                }
            }))
        };

        let mut buf: Vec<u8> = Vec::new();
        loop {
            tokio::select! {
                chunk = tokio::time::timeout(LINK_IDLE, stream.next()) => {
                    let Ok(chunk) = chunk else {
                        bail!("the link carried nothing for {} s", LINK_IDLE.as_secs());
                    };
                    let Some(chunk) = chunk else { return Ok(()) };
                    buf.extend_from_slice(&chunk.context("reading the link")?);
                    while let Some((event, rest)) = split_event(&buf) {
                        if let Some(data) = event_data(&event) {
                            match serde_json::from_str::<Envelope>(&data) {
                                Ok(env) => {
                                    *self.last_cmd_seq.lock().unwrap() = env.cmd_seq;
                                    self.dispatch(env.cmd_seq, env.command);
                                }
                                Err(e) => tracing::warn!(error = %e, "unreadable command"),
                            }
                        }
                        buf = rest;
                    }
                }
                _ = self.reauth.notified() => {
                    tracing::info!("token refused; re-authenticating");
                    return Ok(());
                }
                _ = relink.notified() => {
                    tracing::warn!("the server has no link for this host; reconnecting");
                    return Ok(());
                }
            }
        }
    }

    async fn hello(&self) -> Result<()> {
        self.refresh_plugin_inventory();
        let mut sessions = Vec::new();
        for s in self.sessions.lock().unwrap().values() {
            let end = *s.events.ended.lock().unwrap();
            let mut entry = with_title(status_json(end), s.events.title.lock().unwrap().current());
            entry = with_harness(entry, s.events.harness.lock().unwrap().as_deref());
            entry = with_attention(entry, &s.events);
            let hook_activity = s.events.hook_activity_now();
            entry = with_hook_activity(entry, hook_activity);
            if let Some(program) = s.events.program_report() {
                entry = with_program_status(entry, &program, hook_activity.is_some());
            }
            if let Some(answered) = s.events.answered_now() {
                entry["terminal_answered"] = json!(answered.as_str());
            }
            if let Some(scheme_report) = s.events.scheme_report_now() {
                entry["terminal_scheme_report"] = json!(scheme_report);
            }
            entry["id"] = json!(s.id);
            entry["output_end_offset"] = json!(s.events.ring.lock().unwrap().end());
            sessions.push(entry);
        }
        // A start still in flight is alive: without it here the server would
        // take it for lost, and the agent would run on with no session.
        for id in self.starting.lock().unwrap().keys() {
            if !sessions.iter().any(|s| s["id"] == json!(id)) {
                sessions.push(json!({
                    "id": id,
                    "status": "starting",
                    "output_end_offset": 0,
                }));
            }
        }
        let died: Vec<String> = self.died.lock().unwrap().clone();
        for id in &died {
            sessions.push(json!({
                "id": id,
                "status": "failed",
                "end_reason": EndReason::HostRestart.as_str(),
                "output_end_offset": 0,
            }));
        }
        let mut body = self.capabilities();
        body["sessions"] = json!(sessions);
        body["last_cmd_seq"] = json!(*self.last_cmd_seq.lock().unwrap());
        let status = self.post("/v1/runtime/hello", &body).await?;
        if !status.is_success() {
            anyhow::bail!("hello answered {status}");
        }
        // Reported: they need not be reported again.
        self.died.lock().unwrap().clear();
        self.write_table();
        Ok(())
    }

    /// Takes one command off the link without ever waiting on a session
    /// (B-0). A start runs as its own task; until it returns, the commands
    /// for its session queue behind it, so they still apply in order. Every
    /// other command returns at once.
    fn dispatch(self: &Arc<Self>, cmd_seq: u64, command: Command) {
        match &command {
            Command::Input { .. } | Command::Resize { .. } | Command::McpMessage { .. } => {
                tracing::debug!(
                    seq = cmd_seq,
                    kind = command.kind(),
                    session = command.session(),
                    "command"
                )
            }
            _ => tracing::info!(
                seq = cmd_seq,
                kind = command.kind(),
                session = command.session(),
                "command"
            ),
        }
        match command {
            Command::Start { ref session, .. } => {
                let id = session.clone();
                {
                    let mut starting = self.starting.lock().unwrap();
                    let sessions = self.sessions.lock().unwrap();
                    if starting.contains_key(&id) || sessions.contains_key(&id) {
                        tracing::warn!(session = %id, "start for a session that exists; ignored");
                        return;
                    }
                    // In-flight starts hold their slot, or N concurrent
                    // starts would all pass the check in `start`.
                    if sessions.len() + starting.len() >= self.config.max_sessions as usize {
                        drop((starting, sessions));
                        tracing::warn!(session = %id, reason = "max_sessions reached", "start refused");
                        let host = self.clone();
                        tokio::spawn(async move { host.post_start_failure(&id).await });
                        return;
                    }
                    starting.insert(id.clone(), Vec::new());
                }
                let host = self.clone();
                tokio::spawn(async move {
                    host.clone().handle(command).await;
                    // A start that failed leaves its queue here: drop it.
                    host.starting.lock().unwrap().remove(&id);
                });
            }
            Command::Refresh
            | Command::TerminalImage { .. }
            | Command::AgentInstall { .. }
            | Command::ChildWorkspace { .. }
            | Command::WorkspaceCreate { .. }
            | Command::Diag { .. } => {
                tokio::spawn(self.clone().handle(command));
            }
            command => {
                if let Some(id) = command.session() {
                    let mut starting = self.starting.lock().unwrap();
                    if let Some(queue) = starting.get_mut(id) {
                        queue.push(command);
                        return;
                    }
                }
                self.handle_now(command);
            }
        }
    }

    /// Applies one command, a start to the end of its start.
    async fn handle(self: Arc<Self>, command: Command) {
        match command {
            Command::Start {
                session,
                workspace,
                provider,
                interaction,
                terminal,
                mcp,
                context,
                resume,
                provider_credential,
                model,
                permission_mode,
                spawn,
                resumed_from,
                child_of,
                cwd,
                typed_input,
                terminal_brightness,
                credentials,
            } => {
                self.start(
                    session,
                    workspace,
                    provider,
                    interaction,
                    terminal,
                    mcp,
                    context,
                    resume.map(|r| (r, resumed_from)),
                    provider_credential,
                    model,
                    child_of,
                    (
                        permission_mode,
                        spawn,
                        cwd,
                        typed_input,
                        terminal_brightness,
                        credentials,
                    ),
                )
                .await
            }
            Command::Refresh => {
                self.refresh_plugin_inventory();
                self.probe_agents();
                self.probe_sign_in(false);
                let _ = self
                    .post("/v1/runtime/inventory", &self.capabilities())
                    .await;
            }
            Command::TerminalImage {
                session,
                image,
                size,
                blake3,
                ext,
            } => {
                tokio::spawn(self.stage_image(session, image, size, blake3, ext));
            }
            Command::AgentInstall { job, agent, op } => self.agent_job(job, agent, op).await,
            Command::ChildWorkspace {
                request,
                op,
                child,
                parent,
                target,
            } => {
                self.child_workspace(request, op, child, parent, target)
                    .await
            }
            Command::WorkspaceCreate { request, name, git } => {
                self.create_workspace(request, name, git).await
            }
            Command::Diag { request_id } => self.diag(request_id).await,
            command => self.handle_now(command),
        }
    }

    /// Applies a command that is neither a start nor a refresh. It never
    /// waits: what can block (a stop, a resize, behind a PTY write that holds
    /// the session) runs on a blocking thread.
    fn handle_now(&self, command: Command) {
        match command {
            Command::Start { .. }
            | Command::Refresh
            | Command::TerminalImage { .. }
            | Command::AgentInstall { .. }
            | Command::ChildWorkspace { .. }
            | Command::WorkspaceCreate { .. }
            | Command::Diag { .. } => {
                debug_assert!(false, "{} handled inline", command.kind());
            }
            Command::McpMessage {
                session,
                connection,
                message,
            } => {
                let senders = self
                    .subscribers
                    .lock()
                    .unwrap()
                    .get(&(session, connection))
                    .cloned()
                    .unwrap_or_default();
                for tx in senders {
                    let _ = tx.try_send(json!({ "message": message }));
                }
            }
            Command::End { session } => {
                if let Some(s) = self.session(&session) {
                    tokio::task::spawn_blocking(move || {
                        s.session.lock().unwrap().stop(DEFAULT_GRACE)
                    });
                }
            }
            Command::Park { session } => {
                if let Some(s) = self.session(&session) {
                    s.parking.store(true, Ordering::SeqCst);
                    tokio::task::spawn_blocking(move || {
                        s.session.lock().unwrap().stop(DEFAULT_GRACE)
                    });
                }
            }
            Command::Wake {
                session,
                kind,
                mark,
            } => {
                if let Some(s) = self.session(&session) {
                    let kind = match kind.as_str() {
                        "events" => Some("events"),
                        "message" => Some("message"),
                        _ => None,
                    };
                    let mark = mark.max(0);
                    let events = &s.events;
                    if let Some(kind) = kind.filter(|_| mark > *events.woken.lock().unwrap()) {
                        if !events.hooks.wake {
                            tracing::warn!(
                                %session,
                                kind,
                                mark,
                                "something is unread, but this session's agent has no waker"
                            );
                        } else if events.armed.load(Ordering::SeqCst) == 0 {
                            tracing::info!(
                                %session,
                                kind,
                                mark,
                                "something is unread; no waker is armed now, the agent's next one wakes it"
                            );
                        } else {
                            tracing::info!(%session, kind, mark, "something is unread: waking the agent");
                        }
                    }
                    events.unread.send_replace((kind, mark));
                }
            }
            Command::Input { session, data } => {
                if let (Some(s), Ok(bytes)) =
                    (self.session(&session), BASE64.decode(data.as_bytes()))
                {
                    let answered = s.events.saw_input(&bytes);
                    let _ = s.input.send(bytes);
                    if answered {
                        s.events.wake.notify_one();
                    }
                }
            }
            Command::Resize {
                session,
                cols,
                rows,
            } => {
                if let (Some(s), Some(size)) =
                    (self.session(&session), TerminalSize::new(cols, rows))
                {
                    tokio::task::spawn_blocking(move || {
                        let mut guard = s.session.lock().unwrap();
                        let Interaction::Terminal(term) = guard.interaction();
                        let _ = term.resize(size);
                    });
                }
            }
            Command::Replay { session, from } => {
                if let Some(s) = self.session(&session) {
                    *s.sent.lock().unwrap() = from;
                    s.events.wake.notify_one();
                }
            }
        }
    }

    fn session(&self, id: &str) -> Option<Arc<HostSession>> {
        self.sessions.lock().unwrap().get(id).cloned()
    }

    #[allow(clippy::too_many_arguments)]
    async fn start(
        self: Arc<Self>,
        id: String,
        workspace: String,
        provider_id: String,
        interaction: Option<String>,
        size: Size,
        mcp: Vec<crate::mcp::McpGrant>,
        context: bool,
        resume: Option<(String, Option<String>)>,
        provider_credential: Option<String>,
        model: Option<String>,
        child_of: Option<String>,
        (permission_mode, spawn, cwd, typed_input, terminal_brightness, credentials): StartExtras,
    ) {
        #[cfg(not(unix))]
        let _ = credentials;
        if !self.start_wanted(&id).await {
            tracing::warn!(session = %id, "Storm no longer wants this start: dropped");
            return;
        }
        let (resume, resumed_from) = match resume {
            Some((r, from)) => (Some(r), from),
            None => (None, None),
        };
        let refuse = |reason: &str| {
            tracing::warn!(session = %id, reason, "start refused");
        };
        if interaction.as_deref().is_some_and(|i| i != "terminal") {
            refuse("unsupported interaction");
            return self.post_start_failure(&id).await;
        }
        let typed_input = typed_input.filter(|t| !t.is_empty());
        if let Some(text) = &typed_input
            && (provider_id != crate::typed::PROVIDER || !crate::typed::allowed(text))
        {
            refuse("typed input is one line for a Shell");
            return self.post_start_failure(&id).await;
        }
        if self.sessions.lock().unwrap().len() >= self.config.max_sessions as usize {
            refuse("max_sessions reached");
            return self.post_start_failure(&id).await;
        }
        let Some(mut dir) = resolve_workspace(&self.config.workspace_roots, &workspace) else {
            refuse("no such workspace");
            return self.post_start_failure(&id).await;
        };
        let Some(provider) = self
            .providers
            .iter()
            .find(|p| p.id().as_str() == provider_id)
            .cloned()
        else {
            refuse("no such provider");
            return self.post_start_failure(&id).await;
        };
        // 136a: on an isolated host no session runs as this account: one
        // its provider cannot start through the helper does not start.
        if self.config.isolated() && !provider.isolated() {
            refuse("isolation is on and this host cannot isolate a session");
            return self.post_start_failure(&id).await;
        }
        let Some(size) = TerminalSize::new(size.cols, size.rows) else {
            refuse("bad size");
            return self.post_start_failure(&id).await;
        };
        if let Some(r) = &resume
            && !crate::harness::valid_id(&provider_id, r)
        {
            refuse("not a session this provider can resume");
            return self.post_start_failure(&id).await;
        }
        // 145b: checked again here, since the value reaches argv.
        let model_args = match model
            .as_deref()
            .map(|m| crate::profile::model_args(&provider_id, m))
        {
            None => None,
            Some(Ok(args)) => Some(args),
            Some(Err(why)) => {
                tracing::warn!(session = %id, reason = %why, "start refused: model_unavailable");
                return self.post_start_failure(&id).await;
            }
        };
        // 146b: checked here too; a mode this agent does not take fails. A
        // child's is its parent's, passed through the same way (151 N5).
        let mode = match crate::profile::permission_mode(
            &provider_id,
            permission_mode.as_deref().unwrap_or("default"),
        ) {
            Ok(mode) => mode,
            Err(why) => {
                tracing::warn!(session = %id, reason = %why, "start refused: permission_mode_unavailable");
                return self.post_start_failure(&id).await;
            }
        };
        let isolated = self.config.isolated();
        if let Some(parent) = &child_of {
            // 145e: a child resumes only itself, from the conversation it
            // kept when it was parked.
            let resumes_another = resume.is_some() && resumed_from.as_deref() != Some(id.as_str());
            if !crate::credential_paths::session_id_ok(parent) || *parent == id || resumes_another {
                refuse("not a parent this session can have");
                return self.post_start_failure(&id).await;
            }
        }
        // 151 N6: off the sandbox a child starts as a plain session of
        // this account, in its parent's workspace or in `cwd`.
        if let Some(cwd) = &cwd {
            if isolated {
                refuse("an isolated session starts in its workspace, never a cwd");
                return self.post_start_failure(&id).await;
            }
            match crate::config::resolve_cwd(&self.config.workspace_roots, cwd) {
                Ok(real) => dir = real,
                Err(crate::config::CwdRefusal::Gone) => {
                    tracing::warn!(session = %id, "start refused: cwd_gone");
                    return self.post_start_ended(&id, EndReason::CwdGone).await;
                }
                Err(crate::config::CwdRefusal::Outside) => {
                    refuse("cwd is not a canonical directory inside a workspace root");
                    return self.post_start_failure(&id).await;
                }
            }
        }
        if isolated && let Err(reason) = self.isolation_ready().await {
            // 136j: no session starts on a host whose isolation is not
            // verified; those already running keep running.
            tracing::warn!(session = %id, reason, "start refused: isolation_unavailable");
            return self
                .post_start_ended(&id, EndReason::IsolationUnavailable)
                .await;
        }
        if isolated {
            // 136f: only a path that cannot rotate the account's login, or
            // nothing; never the account's own login.
            let refused = {
                let names = provider.env_names();
                let env_set = |k: &str| names.iter().any(|(n, set)| *set && n == k);
                let account_home = self.state_dir.join("home");
                let codex_home = crate::codex::home(&self.state_dir);
                let setup = crate::credential_paths::Setup {
                    provider: &provider_id,
                    synced: provider_credential.is_some(),
                    env_set: &env_set,
                    any_api_key: names.iter().any(|(n, set)| {
                        *set && n.to_str().is_some_and(|n| n.ends_with("_API_KEY"))
                    }),
                    account_home: &account_home,
                    codex_home: &codex_home,
                };
                crate::credential_paths::check(&setup).err()
            };
            if let Some(reason) = refused {
                tracing::warn!(session = %id, reason, "start refused: credential_unavailable");
                return self
                    .post_start_ended(&id, EndReason::CredentialUnavailable)
                    .await;
            }
            if resume.is_some()
                && !resumed_from
                    .as_deref()
                    .is_some_and(crate::credential_paths::session_id_ok)
            {
                refuse("an isolated resume needs the session it resumes");
                return self.post_start_failure(&id).await;
            }
        }
        // Token sync (AM71): pulled before anything is written; any failure
        // ends the launch, never a fallback to this host's own login.
        let synced = match provider_credential.as_deref() {
            None => None,
            Some(kind) => match self.synced_login(&id, kind, &provider_id).await {
                Ok(synced) => Some(synced),
                Err(e) => {
                    tracing::warn!(session = %id, error = %e, "start refused");
                    return self.post_start_failure(&id).await;
                }
            },
        };
        let is_synced = synced.is_some();
        // What the provider gets with or without grants (AM66), then its MCP
        // config (AM32). Written before the agent starts; a session whose
        // config cannot be written does not start rather than start without
        // its integrations.
        let session_dir = crate::mcp::session_dir(&self.state_dir, &id);
        // 136i: an isolated session's bridge socket and inbox are its own,
        // in its directory, made before `start` so the helper shares them.
        if isolated && let Err(e) = self.clone().session_socket(&id) {
            tracing::warn!(session = %id, error = %format!("{e:#}"), "could not bind the session's bridge socket");
            return self.post_start_failure(&id).await;
        }
        let mut launch = match crate::mcp::provider_baseline(&provider_id, &session_dir, &dir) {
            Ok(extras) => extras,
            Err(e) => {
                tracing::warn!(session = %id, error = %format!("{e:#}"), "could not write the instructions config");
                return self.post_start_failure(&id).await;
            }
        };
        let codex_plan = match self.codex_baseline(&provider_id, &dir) {
            Ok((extras, plan)) => {
                launch.args.extend(extras.args);
                launch.env.extend(extras.env);
                plan
            }
            Err(e) => {
                tracing::warn!(session = %id, error = %format!("{e:#}"), "could not write the Codex config");
                return self.post_start_failure(&id).await;
            }
        };
        // A session's plugins (decision 131): a Claude Code session's local
        // servers join its `mcp.json` (Codex's are switched in its home,
        // above), and everything it will not have is named. Only when the
        // host keeps sessions to Storm's servers: otherwise Claude Code loads
        // its plugins itself (decision 132).
        let storm_only = self.config.agent_mcp == crate::config::AgentMcp::StormOnly;
        let is_claude = crate::profile::get(&provider_id).and_then(|p| p.mcp)
            == Some(crate::profile::Mcp::ClaudeCode);
        let plugin_plan = if codex_plan.is_some() {
            codex_plan
        } else if storm_only && !mcp.is_empty() && is_claude {
            let helper = provider.helper_command();
            let allow = self.config.plugin_mcp == crate::config::PluginMcp::Allow;
            let workspace = dir.clone();
            tokio::task::spawn_blocking(move || {
                crate::plugins::session_plan(helper, allow, &workspace)
            })
            .await
            .ok()
        } else {
            None
        };
        let plugin_servers = plugin_plan
            .as_ref()
            .map(|p| p.local.clone())
            .unwrap_or_default();
        let taken = match crate::profile::get(&provider_id).and_then(|p| p.mcp) {
            _ if storm_only => Default::default(),
            Some(crate::profile::Mcp::ClaudeCode) => crate::plugins::claude_names(&dir),
            Some(crate::profile::Mcp::OpenCode) => crate::mcp::opencode_names(),
            _ => Default::default(),
        };
        let own = crate::mcp::AgentServers {
            storm_only,
            taken: &taken,
        };
        let reads_storm = mcp.iter().any(|g| g.id == crate::mcp::STORM_CONNECTION);
        let spawned = child_of.is_some() && reads_storm;
        // 146a: a child's own Storm tools, and a spawning parent's spawn
        // tools, are allowed outright, as are a top-level session's reads
        // and deletes (149b), so the person sees Storm's dialog and never
        // the CLI's prompt for it.
        let mut layer = crate::mcp::StormLayer::new(
            spawned,
            spawn && reads_storm && child_of.is_none(),
            mode.opencode_permission.clone(),
        );
        if reads_storm && child_of.is_none() {
            layer = layer.reading().deleting();
        }
        // 161-2: both a top-level session and a child can hold the
        // "Notifies you" capability, so this is pre-allowed regardless of
        // `child_of` — the server's own capability check still gates
        // whether the tool is even listed.
        if reads_storm {
            layer = layer.notifying();
        }
        let plugin_plan = match self.mcp_launch(
            &id,
            &provider_id,
            &dir,
            &mcp,
            &plugin_servers,
            &own,
            &layer,
        ) {
            Ok((extras, plan)) => {
                launch.args.extend(extras.args);
                launch.env.extend(extras.env);
                plugin_plan.or(plan)
            }
            Err(e) => {
                tracing::warn!(session = %id, error = %format!("{e:#}"), "could not write the MCP config");
                return self.post_start_failure(&id).await;
            }
        };
        let mut start_report = match &plugin_plan {
            Some(plan) => {
                {
                    let mut found = self.launch_remote.lock().unwrap();
                    for e in &plan.remote {
                        if !found.contains(e) && found.len() < PLUGIN_REMOTE_MAX {
                            found.push(e.clone());
                        }
                    }
                }
                if let Some(text) = plan.notice() {
                    let path = session_dir.join(crate::plugins::NOTICE_FILE);
                    match crate::mcp::write_private(&path, text.as_bytes()) {
                        Ok(()) => launch
                            .env
                            .push((crate::plugins::NOTICE_ENV.into(), path.into_os_string())),
                        Err(e) => {
                            tracing::warn!(session = %id, error = %format!("{e:#}"), "could not write the MCP notice")
                        }
                    }
                }
                plan.report()
            }
            None => serde_json::Value::Null,
        };
        let hooks = self
            .gates
            .lock()
            .unwrap()
            .hooks(&provider_id, child_of.is_some());
        let (input, mut queue) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        let events = Events::new(
            self.config.scrollback_bytes,
            crate::profile::get(&provider_id).is_none_or(|p| p.titles),
            hooks,
            child_of.is_some(),
        );
        // The inbox ConPTY answers DA1 itself, so the probe never passes.
        let events = Arc::new(if cfg!(windows) || !self.config.program_status {
            events
        } else if self.program_breaker.closed() {
            events.with_program_status(&id, input.clone(), self.program_breaker.clone())
        } else {
            tracing::warn!(session = %id, "OSC 7501 records failed to parse on this host; not answering the probe until it restarts");
            events
        });
        self.leaders
            .lock()
            .unwrap()
            .insert(id.clone(), events.leader.subscribe());
        let pins = synced.as_ref().map(|(pins, _)| pins);
        let allow = if is_claude {
            layer.claude_allow()
        } else {
            Vec::new()
        };
        match self.harness_launch(&id, &provider_id, resume.as_deref(), &events, pins, &allow) {
            Ok(extras) => {
                launch.args.extend(extras.args);
                launch.env.extend(extras.env);
            }
            // A session that cannot report its id still runs; it only cannot
            // be resumed. A resume still names its conversation, and a synced
            // session's pins and Storm's allows (146a) live in the same file.
            Err(e) => {
                tracing::warn!(session = %id, error = %format!("{e:#}"), "could not set up resume");
                if resume.is_some() || is_synced || !allow.is_empty() {
                    return self.post_start_failure(&id).await;
                }
            }
        }
        if crate::secret::capabilities().contains(&crate::secret::CAPABILITY) {
            self.secret_launch(&id, &events, &mut launch.env);
        }
        if let Some((_, token)) = synced {
            launch
                .env_remove
                .extend(crate::credential::ENV_REMOVE.map(Into::into));
            launch
                .secret_env
                .push((crate::credential::TOKEN_ENV.into(), token));
        }
        #[cfg(unix)]
        if credentials.as_ref().is_some_and(|c| c.ssh) {
            self.clone().ssh_agent(&id, &mut launch, isolated);
        }
        if let Some(c) = credentials.as_ref().filter(|c| !c.http.is_empty()) {
            if isolated {
                tracing::warn!(session = %id, "no http credential broker on an isolated host");
            } else {
                self.clone().http_broker(&id, &mut launch, &c.http);
            }
        }
        launch.child_of = child_of.clone();
        if isolated {
            launch
                .env_remove
                .extend(crate::credential_paths::REFRESHABLE_ENV.map(Into::into));
            if let (Some(conversation), Some(from)) = (&resume, &resumed_from) {
                launch.resumed_from = Some((from.clone(), conversation.clone()));
            }
        }
        // Storm is the only thing that updates its own copy (133-2); on an
        // isolated host no session can write where agents live (136g).
        if provider_id == "claude-code"
            && (isolated
                || provider
                    .resolved()
                    .is_some_and(|b| crate::agents::source(&b, &self.state_dir) == "storm"))
        {
            launch.env.push(("DISABLE_AUTOUPDATER".into(), "1".into()));
        }
        if provider_id == "opencode" && isolated {
            launch
                .env
                .push(("OPENCODE_DISABLE_AUTOUPDATE".into(), "true".into()));
        }
        // Before the opening prompt, which may be positional.
        if let Some(args) = model_args {
            launch.args.extend(args.into_iter().map(Into::into));
        }
        launch.args.extend(mode.args.into_iter().map(Into::into));
        // A resumed conversation has read its note already.
        let launch = crate::mcp::with_opening_prompt(
            launch,
            &provider_id,
            crate::mcp::opening_prompt(context && resume.is_none(), spawned, resume.is_some()),
        );
        let spec = SessionSpec {
            session_id: id.clone(),
            workspace: dir,
            interaction: InteractionSpec::Terminal(size),
            launch,
            terminal_brightness: terminal_brightness
                .as_deref()
                .and_then(crate::provider::TerminalBrightness::parse),
        };
        tracing::info!(session = %id, provider = %provider_id, %workspace, synced = is_synced, "starting");
        let begun = std::time::Instant::now();
        let mut provider_start = {
            let events: Arc<dyn SessionEvents> = events.clone();
            tokio::task::spawn_blocking(move || provider.start(spec, events))
        };
        // A child's start includes its clone, which the helper allows
        // 660 s (137-1).
        let deadline = if child_of.is_some() {
            CHILD_START_DEADLINE
        } else {
            START_DEADLINE
        };
        let started = match tokio::time::timeout(deadline, &mut provider_start).await {
            Ok(started) => started,
            Err(_) => {
                tracing::warn!(
                    session = %id,
                    deadline_s = deadline.as_secs(),
                    "start did not return in time; reporting it failed"
                );
                // Whatever it returns now has no session to belong to.
                tokio::spawn(async move {
                    if let Ok(Ok(mut late)) = provider_start.await {
                        tokio::task::spawn_blocking(move || late.stop(Duration::ZERO));
                    }
                });
                return self.post_start_failure(&id).await;
            }
        };
        let session = match started {
            Ok(Ok(session)) => session,
            Ok(Err(crate::provider::StartError::Ended(reason, e))) => {
                tracing::warn!(session = %id, error = %e, "start failed");
                return self.post_start_ended(&id, reason).await;
            }
            Ok(Err(e)) => {
                tracing::warn!(session = %id, error = %e, "start failed");
                return self.post_start_failure(&id).await;
            }
            Err(e) => {
                tracing::error!(session = %id, error = %e, "start panicked");
                return self.post_start_failure(&id).await;
            }
        };
        // A child's own workspace: its record says what it starts from, and
        // WS-9 is told its directory under the name the server gave it.
        let made = events.child.lock().unwrap().take();
        if let (Some(_), Some(made)) = (&child_of, made) {
            if !start_report.is_object() {
                start_report = json!({});
            }
            start_report["child_workspace"] = json!({
                "mode": match made.mode {
                    crate::isolation::ChildMode::Clone => "clone",
                    crate::isolation::ChildMode::Scratch => "scratch",
                },
                "commit": made.commit,
                "branch": made.branch,
                "submodules": made.submodules,
                "large_files": made.large_files,
            });
            self.child_paths
                .lock()
                .unwrap()
                .insert(id.clone(), made.path.clone());
            let host = self.clone();
            tokio::spawn(async move {
                let _ = host
                    .post("/v1/runtime/inventory", &host.capabilities())
                    .await;
            });
        }
        let host_session = Arc::new(HostSession {
            id: id.clone(),
            provider: provider_id.clone(),
            session: Mutex::new(session),
            events,
            sent: Mutex::new(0),
            running_sent: AtomicBool::new(false),
            start_report,
            title_sent: Mutex::new((Title::default(), None)),
            harness_sent: Mutex::new(None),
            attention_sent: Mutex::new(None),
            activity_sent: Mutex::new(None),
            program_sent: Mutex::new(None),
            answered_sent: Mutex::new(None),
            scheme_report_sent: Mutex::new(None),
            parking: AtomicBool::new(false),
            input,
        });
        // The writer: one per session, in order. Each write is bounded by the
        // CLI provider's input deadline, so a hung agent costs this task
        // seconds, never the link.
        let writer = host_session.clone();
        tokio::spawn(async move {
            while let Some(bytes) = queue.recv().await {
                let s = writer.clone();
                let result = tokio::task::spawn_blocking(move || {
                    let mut guard = s.session.lock().unwrap();
                    let Interaction::Terminal(term) = guard.interaction();
                    term.write(&bytes)
                })
                .await;
                if let Ok(Err(e)) = result {
                    tracing::debug!(session = %writer.id, error = %e, "input not delivered");
                }
                if writer.events.ended.lock().unwrap().is_some() {
                    break;
                }
            }
        });
        self.sessions
            .lock()
            .unwrap()
            .insert(id.clone(), host_session.clone());
        self.write_table();
        tracing::info!(
            session = %id,
            provider = %provider_id,
            %workspace,
            took_ms = begun.elapsed().as_millis() as u64,
            "session started"
        );
        if let Some(text) = typed_input {
            tokio::spawn(type_when_ready(host_session.clone(), text));
        }
        tokio::spawn(self.clone().upload(host_session));
        // What arrived while it started, in order. The lock is held
        // throughout, so a newer command waits for these rather than
        // overtaking them.
        let mut starting = self.starting.lock().unwrap();
        for command in starting.remove(&id).unwrap_or_default() {
            self.handle_now(command);
        }
    }

    /// Asks Storm, before anything runs, whether it still wants this start.
    /// One read late from a stale link (a VM resumed, bytes held in a send
    /// buffer while the link was down) has failed there by now and is
    /// answered `start_unwanted`; it never runs. Any other answer, or none,
    /// goes on as before.
    async fn start_wanted(&self, id: &str) -> bool {
        let asked = self
            .post_for_response(
                &format!("/v1/runtime/sessions/{id}/status"),
                &json!({"status": "starting"}),
                Some(START_CHECK_WAIT),
            )
            .await;
        match asked {
            Ok(r) if r.status() == reqwest::StatusCode::CONFLICT => {
                !r.text().await.unwrap_or_default().contains(START_UNWANTED)
            }
            _ => true,
        }
    }

    async fn post_start_failure(&self, id: &str) {
        self.post_start_ended(id, EndReason::StartFailure).await
    }

    async fn post_start_ended(&self, id: &str, reason: EndReason) {
        self.forget_mcp(id);
        let _ = self
            .post(
                &format!("/v1/runtime/sessions/{id}/status"),
                &json!({ "status": "failed", "end_reason": reason.as_str() }),
            )
            .await;
    }

    /// Posts a session's output in order, then its status, until it has ended
    /// and everything has been acknowledged.
    async fn upload(self: Arc<Self>, s: Arc<HostSession>) {
        let mut retry = Duration::from_millis(250);
        let mut status_retry_at: Option<std::time::Instant> = None;
        loop {
            // A shutdown ends this session itself, and says so in the next
            // `hello`, not here (AM37).
            if self.shutting_down.load(Ordering::SeqCst) {
                return;
            }
            // Wait for the link before posting anything.
            let mut up = self.link_up.subscribe();
            while !*up.borrow_and_update() {
                if up.changed().await.is_err() {
                    return;
                }
            }

            if !s.running_sent.load(Ordering::SeqCst) {
                match self
                    .post(
                        &format!("/v1/runtime/sessions/{}/status", s.id),
                        &running_report(&s.start_report),
                    )
                    .await
                {
                    Ok(st) if st.is_success() => s.running_sent.store(true, Ordering::SeqCst),
                    _ => {
                        tokio::time::sleep(retry).await;
                        retry = (retry * 2).min(Duration::from_secs(5));
                        continue;
                    }
                }
            }

            let from = *s.sent.lock().unwrap();
            let read = s.events.ring.lock().unwrap().read(from, BATCH);
            let drained = match read {
                Read::Data { from, bytes } => {
                    let body = json!({ "offset": from, "data": BASE64.encode(&bytes) });
                    match self
                        .post(
                            &format!("/v1/runtime/sessions/{}/terminal/output", s.id),
                            &body,
                        )
                        .await
                    {
                        Ok(st) if st.is_success() => {
                            *s.sent.lock().unwrap() = from + bytes.len() as u64;
                            retry = Duration::from_millis(250);
                        }
                        _ => {
                            tokio::time::sleep(retry).await;
                            retry = (retry * 2).min(Duration::from_secs(5));
                            continue;
                        }
                    }
                    false
                }
                Read::Gap { to, .. } => {
                    *s.sent.lock().unwrap() = to;
                    continue;
                }
                Read::UpToDate | Read::Beyond { .. } => true,
            };

            let title = s.events.title.lock().unwrap().current().clone();
            let harness = s.events.harness.lock().unwrap().clone();
            let end = *s.events.ended.lock().unwrap();
            let (sent, posted_at) = s.title_sent.lock().unwrap().clone();
            let harness_changed = harness != *s.harness_sent.lock().unwrap();
            let attention = s.events.attention_now();
            let attention_changed =
                attention.is_some_and(|a| a != *s.attention_sent.lock().unwrap());
            let activity = s.events.hook_activity_now();
            let activity_changed = activity != *s.activity_sent.lock().unwrap();
            let program = s.events.program_report();
            let program_changed = program != *s.program_sent.lock().unwrap();
            let (mut notices, mut notices_dropped) = s.events.pending_notices();
            // 161-R1 fix 5: a notice queued on the session's very last
            // output might still be in flight to the server when `ended`
            // lands (the reader thread calls `output` before `draining`
            // before `ended`, all in order, but can lose the CPU between
            // any of them). A notice already visible while the reader is
            // at EOF belongs to the end report, not this post, however
            // this post was triggered.
            if end.is_none() && s.events.is_draining() {
                notices = Vec::new();
                notices_dropped = 0;
            }
            let notices_pending = !notices.is_empty() || notices_dropped > 0;
            let answered = s.events.answered_now();
            let answered_changed = answered != *s.answered_sent.lock().unwrap();
            let scheme_report = s.events.scheme_report_now();
            let scheme_report_changed = scheme_report != *s.scheme_report_sent.lock().unwrap();
            if end.is_none()
                && (title != sent
                    || harness_changed
                    || attention_changed
                    || activity_changed
                    || program_changed
                    || notices_pending
                    || answered_changed
                    || scheme_report_changed)
            {
                let every = if program_changed
                    || attention_changed
                    || notices_pending
                    || answered_changed
                    || scheme_report_changed
                {
                    PROGRAM_EVERY
                } else {
                    TITLE_EVERY
                };
                let wait = posted_at
                    .map_or(Duration::ZERO, |t| every.saturating_sub(t.elapsed()))
                    .max(status_retry_at.map_or(Duration::ZERO, |t| {
                        t.saturating_duration_since(std::time::Instant::now())
                    }));
                if !wait.is_zero() {
                    // 154-R1: output still waiting goes on; only a drained
                    // ring sleeps out the rate limit.
                    if drained {
                        tokio::select! {
                            _ = s.events.wake.notified() => {}
                            _ = tokio::time::sleep(wait) => {}
                        }
                    }
                    continue;
                }
                // 161-R1 fix 4: nothing but the notices or the answered
                // colour changed → a lean post, not a resend of
                // title/activity/program the server already has (no
                // needless `bump`, no title/session frame).
                let only_notices = (notices_pending || answered_changed || scheme_report_changed)
                    && !(title != sent
                        || harness_changed
                        || attention_changed
                        || activity_changed
                        || program_changed);
                let mut body = if only_notices {
                    let mut body = status_json(None);
                    if let Some(a) = answered.filter(|_| answered_changed) {
                        body["terminal_answered"] = json!(a.as_str());
                    }
                    if let Some(sr) = scheme_report.filter(|_| scheme_report_changed) {
                        body["terminal_scheme_report"] = json!(sr);
                    }
                    body
                } else {
                    let mut body = with_hook_activity(
                        with_harness(with_title(status_json(None), &title), harness.as_deref()),
                        activity,
                    );
                    if let Some(attention) = attention {
                        body["attention"] = json!(attention);
                    }
                    if let Some(a) = answered.filter(|_| answered_changed) {
                        body["terminal_answered"] = json!(a.as_str());
                    }
                    if let Some(sr) = scheme_report.filter(|_| scheme_report_changed) {
                        body["terminal_scheme_report"] = json!(sr);
                    }
                    if let Some(p) = &program {
                        body = with_program_status(body, p, activity.is_some());
                        if program_changed {
                            tracing::debug!(
                                session = %s.id,
                                source = ?p.source,
                                state = p.root.as_ref().map(|r| r.state.as_str()),
                                attention = p.attention,
                                "program status"
                            );
                        }
                    }
                    body
                };
                body = with_terminal_notices(body, &notices, notices_dropped);
                match self
                    .post(&format!("/v1/runtime/sessions/{}/status", s.id), &body)
                    .await
                {
                    Ok(st) if st.is_success() => {
                        *s.program_sent.lock().unwrap() = program;
                        *s.answered_sent.lock().unwrap() = answered;
                        *s.scheme_report_sent.lock().unwrap() = scheme_report;
                        *s.title_sent.lock().unwrap() = (title, Some(std::time::Instant::now()));
                        *s.harness_sent.lock().unwrap() = harness;
                        *s.attention_sent.lock().unwrap() = attention.flatten();
                        *s.activity_sent.lock().unwrap() = activity;
                        // 161-R1 fix 5: a fresh check, right before
                        // dropping these from the queue — if the session
                        // ended or started draining while this post was
                        // in flight, leave them queued so the end report
                        // (built from a fresh, unheld read) still carries
                        // them rather than losing them to this post's ack.
                        if s.events.ended.lock().unwrap().is_none() && !s.events.is_draining() {
                            s.events.ack_notices(notices.len(), notices_dropped);
                        }
                        status_retry_at = None;
                        retry = Duration::from_millis(250);
                    }
                    _ => {
                        // A refused status must not hold back output.
                        if drained {
                            tokio::time::sleep(retry).await;
                        } else {
                            status_retry_at = Some(std::time::Instant::now() + retry);
                        }
                        retry = (retry * 2).min(Duration::from_secs(5));
                    }
                }
                continue;
            }
            if !drained {
                continue;
            }
            if let Some(end) = end {
                // 145e: a child Storm asked to park is reported `parked`
                // once its workspace is kept for its resume; otherwise its
                // end is what it was.
                let parked = s.parking.load(Ordering::SeqCst) && self.park_child(&s.id).await;
                let status = if parked {
                    json!({"status": "parked"})
                } else {
                    status_json(Some(end))
                };
                // 161-R1 fix 3: a notice queued just before the session
                // ended (e.g. "done", then exit) still reaches the server,
                // on the same report that ends the session.
                let (notices, notices_dropped) = s.events.pending_notices();
                let body = with_terminal_notices(
                    with_harness(with_title(status, &title), harness.as_deref()),
                    &notices,
                    notices_dropped,
                );
                match self
                    .post(&format!("/v1/runtime/sessions/{}/status", s.id), &body)
                    .await
                {
                    Ok(st) if st.is_success() => {
                        s.events.ack_notices(notices.len(), notices_dropped);
                        self.sessions.lock().unwrap().remove(&s.id);
                        self.forget_mcp(&s.id);
                        self.write_table();
                        tracing::info!(session = %s.id, status = body["status"].as_str().unwrap_or(""), "session ended");
                        // A Shell may have just signed an agent in.
                        self.probe_sign_in(false);
                        return;
                    }
                    _ => {
                        tokio::time::sleep(retry).await;
                        retry = (retry * 2).min(Duration::from_secs(5));
                        continue;
                    }
                }
            }

            // Nothing to send: wait for more, then let a burst gather.
            s.events.wake.notified().await;
            tokio::time::sleep(COALESCE).await;
        }
    }
}

// ---- the MCP Gateway (decision 81f) ---------------------------------------

/// The host-side bound on a forwarded call: the server's own deadline (60 s)
/// plus room for the stream to finish. Never a retry.
const MCP_FORWARD_TIMEOUT: Duration = Duration::from_secs(120);
/// The longest line a bridge may send.
const MCP_LINE_MAX: u64 = 4 * 1024 * 1024;
/// How long a start waits for Storm to say it still wants it.
const START_CHECK_WAIT: Duration = Duration::from_secs(10);
/// Storm's answer for a start it has given up on.
const START_UNWANTED: &str = "start_unwanted";
/// How long a `harness-said` exchange may hold its session's transcript.
const SAID_EXCHANGE: Duration = Duration::from_secs(10);

impl Host {
    /// Writes a session's provider config and registers its handle.
    #[allow(clippy::too_many_arguments)]
    fn mcp_launch(
        &self,
        session: &str,
        provider: &str,
        workspace: &Path,
        grants: &[crate::mcp::McpGrant],
        plugin_servers: &serde_json::Map<String, serde_json::Value>,
        own: &crate::mcp::AgentServers,
        layer: &crate::mcp::StormLayer,
    ) -> Result<(crate::mcp::LaunchExtras, Option<crate::plugins::Plan>)> {
        use crate::profile::Mcp;
        if grants.is_empty() && !own.storm_only && layer.opencode_permission.is_empty() {
            return Ok(Default::default());
        }
        let handle = crate::mcp::new_handle();
        let exe = std::env::current_exe().context("finding this binary for the bridge")?;
        let socket = self.socket_address_for(session);
        let mcp = crate::profile::get(provider).and_then(|p| p.mcp);
        let (extras, plan) = if matches!(mcp, Some(Mcp::Codex | Mcp::Cursor | Mcp::CommandCode)) {
            let grants: Vec<_> = grants
                .iter()
                .filter(|g| crate::mcp::slug_ok(&g.slug))
                .collect();
            match mcp {
                _ if grants.is_empty() => Default::default(),
                Some(Mcp::Codex) => {
                    // G2's prompt is the service's (decision 151 N3).
                    let ask = crate::platform::is_service_context();
                    let extras = match self.codex_home()? {
                        crate::codex::Home::Storm(home) => crate::codex::write_profile(
                            &home,
                            session,
                            &grants,
                            &handle,
                            &socket,
                            &exe,
                            &crate::codex::own_servers(&home),
                            ask,
                        )?,
                        crate::codex::Home::Own(home) => crate::codex::session_servers(
                            &grants,
                            &handle,
                            &socket,
                            &exe,
                            &crate::codex::own_servers(&home),
                            ask,
                        ),
                    };
                    (extras, None)
                }
                Some(Mcp::Cursor) => {
                    let home = account_home()?;
                    let (extras, plan) = crate::cursor::write_session(
                        &crate::mcp::session_dir(&self.state_dir, session),
                        workspace,
                        &home,
                        &crate::cursor::data_dir(&home),
                        &grants,
                        &handle,
                        &socket,
                        &exe,
                        own.storm_only,
                    )?;
                    (extras, Some(plan))
                }
                _ => {
                    let home = account_home()?;
                    let (extras, plan) = crate::command_code::write_session(
                        workspace,
                        &home,
                        &grants,
                        &handle,
                        &socket,
                        &exe,
                        own.storm_only,
                    )?;
                    (extras, Some(plan))
                }
            }
        } else {
            (
                crate::mcp::write_provider_config(
                    provider,
                    &crate::mcp::session_dir(&self.state_dir, session),
                    grants,
                    &handle,
                    &socket,
                    &exe,
                    self.opencode_settings.as_ref(),
                    plugin_servers,
                    own,
                    layer,
                    &|| crate::mcp::opencode_account_files(own.storm_only),
                )?,
                None,
            )
        };
        if !grants.is_empty() && extras != crate::mcp::LaunchExtras::default() {
            self.handles.register(&handle, session, grants);
        }
        Ok((extras, plan))
    }

    /// The home this host's Codex sessions run in (decision 151 N3).
    fn codex_home(&self) -> Result<crate::codex::Home> {
        Ok(
            match self
                .config
                .codex_home_for(crate::platform::is_service_context())
            {
                crate::config::CodexHome::Storm => {
                    crate::codex::Home::Storm(crate::codex::home(&self.state_dir))
                }
                crate::config::CodexHome::Own => crate::codex::Home::Own(crate::codex::own_home()?),
            },
        )
    }

    /// What every Codex session gains, grants or not (decision 130b): its
    /// home, with Storm's own keys for this workspace (written into Storm's
    /// home, or `-c` overrides on the account's own, 151 N3), and under
    /// `storm-only` what keeps the account's servers out and its plugin plan
    /// (decisions 131i, 132c). Nothing for any other provider.
    fn codex_baseline(
        &self,
        provider: &str,
        workspace: &Path,
    ) -> Result<(crate::mcp::LaunchExtras, Option<crate::plugins::Plan>)> {
        if crate::profile::get(provider).and_then(|p| p.mcp) != Some(crate::profile::Mcp::Codex) {
            return Ok(Default::default());
        }
        let exe = std::env::current_exe().context("finding this binary for the hook")?;
        let allow = self.config.plugin_mcp == crate::config::PluginMcp::Allow;
        let storm_only = self.config.agent_mcp == crate::config::AgentMcp::StormOnly;
        let (extras, plan) = match self.codex_home()? {
            crate::codex::Home::Storm(home) => {
                crate::codex::baseline(&home, workspace, &exe, allow, storm_only)?
            }
            crate::codex::Home::Own(home) => {
                crate::codex::baseline_own(&home, workspace, &exe, allow, storm_only)?
            }
        };
        Ok((extras, storm_only.then_some(plan)))
    }

    /// What a session's launch gains so the agent's own session id reaches
    /// this host, with its handle registered (decision 89).
    fn harness_launch(
        &self,
        session: &str,
        provider: &str,
        resume: Option<&str>,
        events: &Arc<Events>,
        synced: Option<&serde_json::Map<String, serde_json::Value>>,
        allow: &[String],
    ) -> Result<crate::mcp::LaunchExtras> {
        if !crate::profile::resumable(provider) {
            return Ok(Default::default());
        }
        let handle = crate::mcp::new_handle();
        let exe = std::env::current_exe().context("finding this binary for the hook")?;
        let (extras, known) = crate::harness::launch(
            provider,
            &crate::mcp::session_dir(&self.state_dir, session),
            &handle,
            &self.socket_address_for(session),
            &exe,
            resume,
            synced,
            &events.hooks,
            allow,
        )?;
        *events.harness.lock().unwrap() = known;
        self.harness_handles.lock().unwrap().insert(
            handle,
            (session.to_string(), provider.to_string(), events.clone()),
        );
        Ok(extras)
    }

    /// The session's own ssh-agent (decision 165-3): `SSH_AUTH_SOCK` in its
    /// environment, proxying to this account's agent when it has one. A
    /// failure is logged and the session starts without it, on the
    /// environment it would have had.
    #[cfg(unix)]
    fn ssh_agent(
        self: Arc<Self>,
        session: &str,
        launch: &mut crate::provider::LaunchExtras,
        isolated: bool,
    ) {
        let dir = crate::mcp::session_dir(&self.state_dir, session);
        let (listener, path) = match crate::ssh_agent::bind(&dir, isolated) {
            Ok(bound) => bound,
            Err(e) => {
                tracing::warn!(session, error = %e, "could not bind the ssh agent's socket");
                return;
            }
        };
        let upstream = if isolated {
            None
        } else {
            launch
                .env
                .iter()
                .rev()
                .find(|(k, _)| k == "SSH_AUTH_SOCK")
                .map(|(_, v)| v.clone())
                .or_else(|| std::env::var_os("SSH_AUTH_SOCK"))
                .map(PathBuf::from)
                .filter(|p| !p.as_os_str().is_empty() && *p != path)
        };
        launch.env.retain(|(k, _)| k != "SSH_AUTH_SOCK");
        launch
            .env
            .push(("SSH_AUTH_SOCK".into(), path.clone().into_os_string()));
        launch.env_remove.retain(|k| k != "SSH_AUTH_SOCK");
        let backend = Arc::new(SshBackend {
            host: self.clone(),
            session: session.to_string(),
        });
        let task = tokio::spawn(crate::ssh_agent::Agent::new(backend, upstream).serve(listener));
        self.ssh_agents
            .lock()
            .unwrap()
            .insert(session.to_string(), task.abort_handle());
    }

    /// Gives the session its own handle and the socket to use it on, for
    /// `storm-runtime secret`. The handle is the session's alone and is
    /// forgotten with it.
    fn secret_launch(
        &self,
        session: &str,
        events: &Arc<Events>,
        env: &mut Vec<(std::ffi::OsString, std::ffi::OsString)>,
    ) {
        let handle = crate::mcp::new_handle();
        self.secret_handles
            .lock()
            .unwrap()
            .insert(handle.clone(), (session.to_string(), events.clone()));
        env.retain(|(k, _)| k != crate::mcp::SOCKET_ENV);
        env.push((crate::secret::HANDLE_ENV.into(), handle.into()));
        env.push((
            crate::mcp::SOCKET_ENV.into(),
            self.socket_address_for(session).into_os_string(),
        ));
    }

    /// The session's loopback HTTP broker (decision 165-6): one base URL in
    /// its environment for each credential named. A failure is logged and
    /// the session starts without them.
    fn http_broker(
        self: Arc<Self>,
        session: &str,
        launch: &mut crate::provider::LaunchExtras,
        names: &[String],
    ) {
        let (listener, port) = match crate::http_broker::bind() {
            Ok(bound) => bound,
            Err(e) => {
                tracing::warn!(session, error = %e, "could not bind the credential broker");
                return;
            }
        };
        let config = match crate::http_broker::Config::new(
            self.client.base(),
            session,
            Arc::new(BrokerAuth(self.clone(), session.to_string())),
        ) {
            Ok(c) => Arc::new(c),
            Err(e) => {
                tracing::warn!(session, error = %e, "could not build the credential broker");
                return;
            }
        };
        let token = crate::http_broker::new_token();
        for (name, value) in crate::http_broker::env(port, &token, names) {
            launch.env.retain(|(k, _)| *k != *name);
            launch.env_remove.retain(|k| *k != *name);
            launch.env.push((name.into(), value.into()));
        }
        let task = tokio::spawn(crate::http_broker::serve(listener, token, config));
        self.http_brokers
            .lock()
            .unwrap()
            .insert(session.to_string(), task.abort_handle());
    }

    /// A synced session's settings pins and its token, pulled for this one
    /// launch while the session is `starting` (AM71).
    async fn synced_login(
        &self,
        session: &str,
        kind: &str,
        provider: &str,
    ) -> Result<
        (
            serde_json::Map<String, serde_json::Value>,
            crate::credential::SecretOsString,
        ),
        crate::credential::SyncError,
    > {
        use crate::credential::{SyncError, check_launch, managed_dir, pull, settings};
        check_launch(kind, provider, &managed_dir())?;
        let pins = settings(|name| std::env::var_os(name))?;
        let token = self
            .token
            .read()
            .await
            .clone()
            .ok_or_else(|| SyncError::Unreachable("no host token yet".into()))?;
        let value = pull(
            self.client.http(),
            self.client.base(),
            &token,
            session,
            || self.reauth.notify_one(),
        )
        .await?;
        Ok((pins, value))
    }

    /// A session ended: its handle stops working and its directory goes.
    /// Fetches a pasted image, checks it, and writes it into the session's
    /// inbox; the server is told the path, or why not. Never retried.
    async fn stage_image(
        self: Arc<Self>,
        session: String,
        image: String,
        size: u64,
        hash: String,
        ext: String,
    ) {
        let staged = self.fetch_image(&session, &image, size, &hash, &ext).await;
        if let Err(e) = &staged {
            tracing::warn!(%session, %image, error = %format!("{e:#}"), "image not staged");
        }
        let body = match staged {
            Ok(path) => json!({ "staged": path }),
            Err(e) => json!({ "failed": format!("{e:#}") }),
        };
        let _ = self
            .post(
                &format!("/v1/runtime/sessions/{session}/terminal/images/{image}"),
                &body,
            )
            .await;
    }

    async fn fetch_image(
        &self,
        session: &str,
        image: &str,
        size: u64,
        hash: &str,
        ext: &str,
    ) -> Result<String> {
        let id_ok = image.strip_prefix("img_").is_some_and(|rest| {
            !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_alphanumeric())
        });
        if !id_ok || !matches!(ext, "png" | "jpg" | "gif" | "webp") {
            bail!("not an image this host stages");
        }
        if self.session(session).is_none() {
            bail!("no such session on this host");
        }
        if size > MAX_IMAGE_BYTES {
            bail!("too large");
        }
        let token = self
            .token
            .read()
            .await
            .clone()
            .ok_or_else(|| anyhow!("no token yet"))?;
        let bytes = self
            .client
            .http()
            .get(format!(
                "{}/v1/runtime/sessions/{session}/terminal/images/{image}",
                self.client.base()
            ))
            .bearer_auth(token)
            .timeout(IMAGE_FETCH_TIMEOUT)
            .send()
            .await
            .context("fetching the image")?
            .error_for_status()
            .context("the server refused the image")?
            .bytes()
            .await
            .context("reading the image")?;
        if bytes.len() as u64 != size || blake3::hash(&bytes).to_hex().as_str() != hash {
            bail!("the image arrived damaged");
        }
        let inbox =
            std::path::absolute(crate::mcp::session_dir(&self.state_dir, session).join(INBOX))?;
        let isolated = self.config.isolated();
        write_image(&inbox, &format!("{image}.{ext}"), &bytes, isolated)
    }

    fn forget_mcp(&self, session: &str) {
        if let Some(task) = self.session_sockets.lock().unwrap().remove(session) {
            task.abort();
        }
        #[cfg(unix)]
        if let Some(task) = self.ssh_agents.lock().unwrap().remove(session) {
            task.abort();
        }
        if let Some(task) = self.http_brokers.lock().unwrap().remove(session) {
            task.abort();
        }
        self.child_paths.lock().unwrap().remove(session);
        self.handles.forget_session(session);
        self.secret_handles
            .lock()
            .unwrap()
            .retain(|_, (s, _)| s != session);
        self.leaders.lock().unwrap().remove(session);
        self.harness_handles
            .lock()
            .unwrap()
            .retain(|_, (s, _, _)| s != session);
        self.subscribers
            .lock()
            .unwrap()
            .retain(|(s, _), _| s != session);
        let _ = std::fs::remove_dir_all(crate::mcp::session_dir(&self.state_dir, session));
        crate::codex::forget(&crate::codex::home(&self.state_dir), session);
    }

    /// `run/mcp.sock`, in a `0700` directory (a named pipe on Windows,
    /// AM55): only this account's processes (the bridges it launched) can
    /// connect.
    fn bind_socket(&self) -> Result<crate::platform::ipc::Listener> {
        let path = crate::mcp::socket_path(&self.state_dir);
        crate::platform::ipc::Listener::bind(&path)
            .with_context(|| format!("binding {}", path.display()))
    }

    /// What a session's bridges and hooks are told to connect to.
    fn socket_address(&self) -> PathBuf {
        crate::platform::ipc::address(&crate::mcp::socket_path(&self.state_dir)).into()
    }

    /// The same for one session: on an isolated host, its own socket in its
    /// own directory (136i), which no other session can reach.
    fn socket_address_for(&self, session: &str) -> PathBuf {
        if self.config.isolated() {
            return crate::mcp::session_dir(&self.state_dir, session).join(crate::mcp::SOCKET);
        }
        self.socket_address()
    }

    /// An isolated session's own bridge socket and inbox (136i), made
    /// before `start` so the helper shares them with the session's group.
    /// The socket is served until the session is forgotten.
    #[cfg(unix)]
    fn session_socket(self: Arc<Self>, session: &str) -> Result<()> {
        let dir = crate::mcp::session_dir(&self.state_dir, session);
        crate::platform::create_private_dir(&dir)?;
        crate::platform::create_private_dir(&dir.join(INBOX))?;
        let listener = crate::isolation::bind_session_socket(&dir.join(crate::mcp::SOCKET))?;
        listener.set_nonblocking(true)?;
        let listener = tokio::net::UnixListener::from_std(listener)?;
        let task = tokio::spawn(
            self.clone()
                .serve_socket(listener.into(), Some(session.to_string())),
        );
        self.session_sockets
            .lock()
            .unwrap()
            .insert(session.to_string(), task.abort_handle());
        Ok(())
    }

    #[cfg(windows)]
    fn session_socket(self: Arc<Self>, _: &str) -> Result<()> {
        bail!("per-session isolation is Linux only")
    }

    async fn serve_socket(
        self: Arc<Self>,
        mut listener: crate::platform::ipc::Listener,
        via: Option<String>,
    ) {
        loop {
            match listener.accept().await {
                Ok(stream) => {
                    tokio::spawn(self.clone().bridge_connection(stream, via.clone()));
                }
                Err(e) => {
                    match &via {
                        Some(session) => {
                            tracing::warn!(%session, error = %e, "session socket accept failed")
                        }
                        None => tracing::warn!(error = %e, "mcp socket accept failed"),
                    }
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
        }
    }

    /// 135a: whether a connection that named `session` may act for it. On a
    /// host that is not `verified` it is handle-only, as before. Otherwise
    /// the connector must descend from the session's leader, and every
    /// failure — no leader, an error, a walk that does not arrive — refuses,
    /// audited on the session.
    ///
    /// On an isolated host (136i), whatever the identity state, it must also
    /// have come in on the session's own socket, from the user the session
    /// was leased.
    async fn admit(&self, peer: Peer, session: &str, kind: &'static str) -> bool {
        let isolated = self.config.isolated();
        let verdict = if isolated {
            isolated_verdict(peer, session, self.leader_of(session).await).await
        } else {
            let Some(process) = peer.process else {
                return true;
            };
            verdict(process, self.leader_of(session).await).await
        };
        match verdict {
            Ok(()) => true,
            Err(why) => {
                self.refuse(session, kind, why).await;
                false
            }
        }
    }

    /// Audits a refusal on its session, never its handle. A precondition
    /// that stopped holding drops the host to `unavailable` there and then,
    /// and the server hears it at once (135d).
    async fn refuse(&self, session: &str, kind: &'static str, why: crate::peer_identity::Mismatch) {
        tracing::warn!(
            target: "storm_runtime::audit",
            %session,
            connection = kind,
            reason = why.as_str(),
            "identity_mismatch: connection refused"
        );
        #[cfg(test)]
        self.refused
            .lock()
            .unwrap()
            .push((session.to_string(), kind, why.as_str()));
        if let crate::peer_identity::Mismatch::Precondition(reason) = why
            && self.peer_identity.downgrade(reason)
        {
            tracing::error!(reason, "bridge identity is now unavailable");
            if *self.link_up.borrow() {
                let _ = self
                    .post("/v1/runtime/inventory", &self.capabilities())
                    .await;
            }
        }
        // The server's audit row (135-2). An older server answers 404, and a
        // flood of refusals is bounded here: the journal line above has each.
        if *self.link_up.borrow() && self.may_report_refusal() {
            let _ = self
                .post_for_response(
                    &format!("/v1/runtime/sessions/{session}/identity-refused"),
                    &json!({"connection": kind, "reason": why.as_str()}),
                    Some(REFUSAL_POST_TIMEOUT),
                )
                .await;
        }
    }

    fn may_report_refusal(&self) -> bool {
        let mut window = self.refusals_reported.lock().unwrap();
        if window.0.elapsed() >= Duration::from_secs(60) {
            *window = (Instant::now(), 0);
        }
        window.1 += 1;
        window.1 <= REFUSALS_PER_MINUTE
    }

    /// The session's leader, waiting a little for one still starting.
    async fn leader_of(&self, session: &str) -> Option<Arc<Leader>> {
        let mut rx = self.leaders.lock().unwrap().get(session)?.clone();
        let found = tokio::time::timeout(LEADER_WAIT, rx.wait_for(Option::is_some)).await;
        found.ok()?.ok()?.clone()
    }

    /// The agent's hook or plugin saying which conversation it is on. Only
    /// a handle this host gave out, and only an id its provider could have
    /// made, is taken.
    async fn harness_reported(&self, report: crate::harness::HarnessLine, peer: Peer) {
        let Some(session) = self
            .harness_handles
            .lock()
            .unwrap()
            .get(&report.handle)
            .map(|(s, _, _)| s.clone())
        else {
            return;
        };
        if !self.admit(peer, &session, "harness").await {
            return;
        }
        let handles = self.harness_handles.lock().unwrap();
        let Some((session, provider, events)) = handles.get(&report.handle) else {
            return;
        };
        if !crate::harness::valid_id(provider, &report.harness_session) {
            tracing::warn!(%session, "a harness session id that is not one; ignored");
            return;
        }
        let mut current = events.harness.lock().unwrap();
        if current.as_deref() != Some(&report.harness_session) {
            tracing::info!(%session, harness = %report.harness_session, "harness session");
            *current = Some(report.harness_session);
            events.wake.notify_one();
        }
    }

    /// The agent's hook or plugin saying its permission prompt waits, or was
    /// answered (134-9). Taken only through a handle this host gave out, as
    /// a harness report is, and only for a session whose adapter reports it.
    async fn attention_reported(&self, report: crate::harness::AttentionLine, peer: Peer) {
        let attention = match report.attention.as_str() {
            crate::harness::PERMISSION_PROMPT => Some(crate::harness::PERMISSION_PROMPT),
            crate::harness::ATTENTION_CLEAR => None,
            _ => return,
        };
        let Some((session, events)) = self
            .harness_handles
            .lock()
            .unwrap()
            .get(&report.handle)
            .map(|(s, _, e)| (s.clone(), e.clone()))
        else {
            return;
        };
        if !events.attention_hooks || !self.admit(peer, &session, "harness").await {
            return;
        }
        let mut current = events.attention.lock().unwrap();
        if *current != attention {
            tracing::info!(%session, attention = ?attention, "permission prompt");
            *current = attention;
            events.wake.notify_one();
        }
    }

    /// The session a hook's handle names, with its events, once the
    /// connection that brought it is admitted as that session's own (135a,
    /// 136i: its own socket, its leased user). Anything else is dropped,
    /// with the refusal audited.
    async fn hook_session(&self, handle: &str, peer: Peer) -> Option<(String, Arc<Events>)> {
        let (session, events) = self
            .harness_handles
            .lock()
            .unwrap()
            .get(handle)
            .map(|(s, _, e)| (s.clone(), e.clone()))?;
        self.admit(peer, &session, "harness")
            .await
            .then_some((session, events))
    }

    /// The agent's hook or plugin saying its turn began or ended, or that
    /// it hit a usage limit (144b). Evidence only, never authority: taken
    /// through the session's own handle and connection, only for a signal
    /// its agent's gate lets through, and only ever shown.
    async fn signal_reported(&self, report: crate::harness::SignalLine, peer: Peer) {
        let Some((session, events)) = self.hook_session(&report.handle, peer).await else {
            return;
        };
        let hooks = events.hooks;
        let changed = match report.signal.as_str() {
            "working" => {
                let mut changed = false;
                if hooks.idle {
                    changed |=
                        events.hook_activity.lock().unwrap().replace("working") != Some("working");
                }
                if hooks.usage_limit {
                    changed |= std::mem::take(&mut *events.usage_limit.lock().unwrap());
                }
                changed
            }
            crate::harness::IDLE if hooks.idle => {
                events.hook_activity.lock().unwrap().replace("idle") != Some("idle")
            }
            crate::harness::USAGE_LIMIT if hooks.usage_limit => {
                !std::mem::replace(&mut *events.usage_limit.lock().unwrap(), true)
            }
            _ => false,
        };
        if changed {
            tracing::debug!(%session, signal = %report.signal, "hook signal");
            events.wake.notify_one();
        }
    }

    /// The agent's hook or plugin with its turn's final message (145c),
    /// passed to the server as it is, at most once: the server decides
    /// whether it is a round's result. Only from a spawned child whose
    /// agent's gate lets its final message through.
    async fn result_reported(&self, report: crate::harness::ResultLine, peer: Peer) {
        let Some((session, events)) = self.hook_session(&report.handle, peer).await else {
            return;
        };
        if !events.hooks.result || !events.spawned || !*self.link_up.borrow() {
            return;
        }
        let mut text = report.final_message;
        if text.len() > crate::harness::MAX_FINAL_MESSAGE {
            let mut end = crate::harness::MAX_FINAL_MESSAGE;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            text.truncate(end);
        }
        let text = events.scrub(&text);
        let mut body = json!({"text": text, "source": crate::harness::PROVIDER_HOOK});
        if let Some(usage) = report.usage {
            body["usage"] = json!(usage);
        }
        let _ = self
            .post(
                &format!("/v1/runtime/sessions/{session}/final-message"),
                &body,
            )
            .await;
    }

    /// A child's tool call its own permissions refused (148b), passed to the
    /// server as data, bounded again here: the server tells the parent.
    /// Only from a spawned child whose agent's gate lets denials through.
    async fn denied_reported(&self, report: crate::harness::DeniedLine, peer: Peer) {
        let Some((session, events)) = self.hook_session(&report.handle, peer).await else {
            return;
        };
        if !events.hooks.denied || !events.spawned || !*self.link_up.borrow() {
            return;
        }
        let denied = report.denied;
        let tool: String = denied
            .tool
            .chars()
            .take(crate::harness::MAX_DENIAL_TOOL)
            .collect();
        if tool.is_empty() {
            return;
        }
        let detail: String = denied
            .detail
            .chars()
            .take(crate::harness::MAX_DENIAL_DETAIL)
            .collect();
        let detail = events.scrub(&detail);
        tracing::info!(%session, %tool, "a child's tool call was denied");
        let _ = self
            .post(
                &format!("/v1/runtime/sessions/{session}/denied"),
                &json!({"tool": tool, "detail": detail, "source": crate::harness::PROVIDER_HOOK}),
            )
            .await;
    }

    /// What a child said (145g), passed to the server as data, each message
    /// bounded again here: `read_output` shows it to the parent. Only from
    /// a spawned child whose agent's gate lets its words through; never
    /// written to any terminal (C9).
    async fn said_reported(&self, session: &str, events: &Events, said: Vec<String>) {
        if !events.hooks.said || !events.spawned || !*self.link_up.borrow() {
            return;
        }
        let mut said: Vec<String> = said
            .iter()
            .filter_map(|t| crate::harness::said_text(t))
            .map(|t| events.scrub(&t))
            .collect();
        if said.len() > crate::harness::MAX_SAID_PER_REPORT {
            said.drain(..said.len() - crate::harness::MAX_SAID_PER_REPORT);
        }
        if said.is_empty() {
            return;
        }
        tracing::debug!(%session, messages = said.len(), "a child said something");
        let messages: Vec<serde_json::Value> =
            said.into_iter().map(|t| json!({"text": t})).collect();
        let posted = self
            .post(
                &format!("/v1/runtime/sessions/{session}/said"),
                &json!({"messages": messages, "source": crate::harness::PROVIDER_HOOK}),
            )
            .await;
        match posted {
            Ok(status) if status.is_success() => {
                if events.said_first("posted") {
                    tracing::info!(%session, "Storm has a child's first words");
                }
            }
            Ok(status) => {
                if events.said_first("refused") {
                    tracing::warn!(%session, %status, "Storm did not take a child's words");
                }
            }
            Err(e) => {
                if events.said_first("unsent") {
                    tracing::warn!(%session, error = %e, "a child's words did not reach Storm");
                }
            }
        }
    }

    /// Claude Code's `harness-said` (145g): told where the last read of its
    /// transcript stopped (from the start for a transcript not read before),
    /// then sent what it read from there and where it stopped.
    async fn transcript_reported<R>(
        &self,
        report: crate::harness::TranscriptLine,
        peer: Peer,
        reader: &mut R,
        mut write: tokio::io::WriteHalf<crate::platform::ipc::Stream>,
    ) where
        R: tokio::io::AsyncBufRead + Unpin,
    {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let Some((session, events)) = self.hook_session(&report.handle, peer).await else {
            return;
        };
        if !events.hooks.said || !events.spawned {
            return;
        }
        let Ok(mut at) = tokio::time::timeout(SAID_EXCHANGE, events.transcript.lock()).await else {
            tracing::debug!(%session, "a child's transcript read waited too long for another");
            return;
        };
        let offset = match &*at {
            Some((path, offset)) if *path == report.transcript => *offset,
            _ => 0,
        };
        let mut answer =
            serde_json::to_vec(&crate::harness::TranscriptAt { offset }).unwrap_or_default();
        answer.push(b'\n');
        if write.write_all(&answer).await.is_err() {
            return;
        }
        let mut line = String::new();
        let read = tokio::time::timeout(SAID_EXCHANGE, reader.read_line(&mut line)).await;
        drop(write);
        let Ok(Ok(_)) = read else {
            tracing::debug!(%session, "a child's transcript read sent nothing back");
            return;
        };
        let Ok(read) = serde_json::from_str::<crate::harness::TranscriptRead>(&line) else {
            tracing::debug!(%session, "a child's transcript read was not understood");
            return;
        };
        if events.said_first("read") {
            tracing::info!(%session, "a child's hook read its transcript");
        }
        if let Some(error) = &read.error
            && events.said_first("unreadable")
        {
            tracing::warn!(%session, %error, "a child's hook could not read its transcript");
        }
        tracing::debug!(%session, from = offset, to = read.offset, messages = read.said.len(), "a child's transcript read");
        *at = Some((report.transcript, read.offset));
        drop(at);
        self.said_reported(&session, &events, read.said).await;
    }

    /// A waker (144c, 145d): held until Storm says something new is unread
    /// for the session, then told its kind, once per mark. One waiter per
    /// session: a newer one releases this one. The session's end, or the
    /// waker going, ends the wait; nothing is ever written to a terminal.
    async fn waiter(
        &self,
        report: crate::harness::WakeLine,
        peer: Peer,
        mut write: tokio::io::WriteHalf<crate::platform::ipc::Stream>,
    ) {
        use tokio::io::AsyncWriteExt;
        let Some((session, events)) = self.hook_session(&report.handle, peer).await else {
            return;
        };
        if !events.hooks.wake {
            return;
        }
        let answer = |a: crate::harness::WakeAnswer| {
            let mut bytes = serde_json::to_vec(&a).unwrap_or_default();
            bytes.push(b'\n');
            bytes
        };
        let me = {
            let mut n = 0;
            events.waiter.send_modify(|w| {
                *w += 1;
                n = *w;
            });
            n
        };
        tracing::info!(%session, armed_by = %report.wake, waiter = me, "waker armed");
        events.armed.store(me, Ordering::SeqCst);
        let _disarm = Disarm(&events.armed, me);
        let mut waiters = events.waiter.subscribe();
        let mut unread = events.unread.subscribe();
        let mut gone = events.gone.subscribe();
        loop {
            if *gone.borrow_and_update() || *waiters.borrow_and_update() != me {
                let _ = write
                    .write_all(&answer(crate::harness::WakeAnswer {
                        wake: None,
                        release: true,
                    }))
                    .await;
                return;
            }
            let (kind, mark) = *unread.borrow_and_update();
            if let Some(kind) = kind
                && mark > *events.woken.lock().unwrap()
            {
                let told = write
                    .write_all(&answer(crate::harness::WakeAnswer {
                        wake: Some(kind.into()),
                        release: false,
                    }))
                    .await;
                if told.is_ok() {
                    let mut woken = events.woken.lock().unwrap();
                    *woken = (*woken).max(mark);
                    tracing::info!(%session, kind, mark, waiter = me, "woke the agent: something is unread");
                } else {
                    tracing::warn!(%session, kind, mark, "the waker went before it could wake the agent");
                }
                return;
            }
            tokio::select! {
                _ = waiters.changed() => {}
                _ = unread.changed() => {}
                _ = gone.changed() => {}
            }
        }
    }

    /// 145e: a child's workspace kept for its resume, once its lease has
    /// ended: the helper marks it parked. `false` on a host without the
    /// helper, or when the helper refuses: the child then ended for good.
    async fn park_child(&self, session: &str) -> bool {
        let Some(link) = self.isolation.clone() else {
            return false;
        };
        let session = session.to_string();
        let parked = tokio::task::spawn_blocking(move || link.child_park(&session)).await;
        match parked {
            Ok(Ok(())) => true,
            Ok(Err(e)) => {
                tracing::warn!(error = %e, "the helper did not keep a parked child's workspace");
                false
            }
            Err(_) => false,
        }
    }

    /// The session a `secret` command's handle names, with its events: its
    /// own secret handle, else its harness handle or its MCP one.
    fn secret_session(&self, handle: &str) -> Option<(String, Arc<Events>)> {
        if let Some((session, events)) = self.secret_handles.lock().unwrap().get(handle) {
            return Some((session.clone(), events.clone()));
        }
        if let Some((session, _, events)) = self.harness_handles.lock().unwrap().get(handle) {
            return Some((session.clone(), events.clone()));
        }
        let session = self.handles.session_of(handle)?;
        let events = self.sessions.lock().unwrap().get(&session)?.events.clone();
        Some((session, events))
    }

    /// `storm-runtime secret …` (decision 165-4): pulls the value from the
    /// server for this session, starts redacting it from the session's
    /// output, and answers on the local socket. Nothing here logs a value.
    async fn secret_requested(
        &self,
        request: crate::secret::SecretLine,
        peer: Peer,
        mut write: tokio::io::WriteHalf<crate::platform::ipc::Stream>,
    ) {
        use crate::secret::{Answer, ErrorBody, Op, PullError};
        use tokio::io::AsyncWriteExt;
        let refuse = |code: &str, message: &str| ErrorBody {
            code: code.into(),
            name: None,
            message: Some(message.into()),
        };
        let answer = 'answer: {
            let Some((session, events)) = self.secret_session(&request.handle) else {
                break 'answer Answer::Refused {
                    storm_error: "not_granted".into(),
                };
            };
            if !self.admit(peer, &session, "secret").await {
                break 'answer Answer::Refused {
                    storm_error: "identity_mismatch".into(),
                };
            }
            if !*self.link_up.borrow() {
                break 'answer Answer::Error {
                    error: PullError::Unreachable.into_body(None),
                };
            }
            let Some(token) = self.token.read().await.clone() else {
                break 'answer Answer::Error {
                    error: refuse("storm_unreachable", "this host has no token yet"),
                };
            };
            if let Err(error) = crate::secret::validate(&request.secret) {
                break 'answer Answer::Error { error };
            }
            let identity = self.credential_identity();
            let server = crate::secret::Server {
                http: self.client.http(),
                base: self.client.base(),
                token: &token,
                session: &session,
                identity,
            };
            let reauth = &self.reauth;
            match &request.secret {
                Op::Get { names } => match crate::secret::pull_many(&server, names, reauth).await {
                    Ok(values) => {
                        Self::redact_delivered(&events, &values);
                        Answer::Values { values }
                    }
                    Err((name, e)) => Answer::Error {
                        error: e.into_body(Some(&name)),
                    },
                },
                Op::GetSet { set } => match crate::secret::pull_set(&server, set, reauth).await {
                    Ok(values) => {
                        Self::redact_delivered(&events, &values);
                        Answer::Values { values }
                    }
                    Err(e) => Answer::Error {
                        error: e.into_body(Some(set)),
                    },
                },
                // Made workspace-scoped, which this host would not serve.
                Op::Generate { name, .. } if identity == crate::secret::IDENTITY_UNVERIFIED => {
                    Answer::Error {
                        error: crate::secret::ErrorBody {
                            code: "identity_unverified".into(),
                            name: Some(name.clone()),
                            message: Some(crate::secret::IDENTITY_TEXT.into()),
                        },
                    }
                }
                op @ Op::Place { name, .. } => {
                    match crate::secret::place(&server, op, reauth).await {
                        Ok(placed) => Answer::Placed { placed },
                        Err(e) => Answer::Error {
                            error: e.into_body(Some(name)),
                        },
                    }
                }
                op @ Op::Generate { name, .. } => {
                    match crate::secret::generate(&server, op, reauth).await {
                        Ok(created) => Answer::Created { created },
                        Err(e) => Answer::Error {
                            error: e.into_body(Some(name)),
                        },
                    }
                }
            }
        };
        // Sized for the worst escaping, so growing never leaves an unwiped copy.
        let capacity = match &answer {
            Answer::Values { values } => values
                .iter()
                .map(|v| v.value.expose().len() * 6 + 128)
                .sum(),
            _ => 0,
        } + 1024;
        let mut bytes = Vec::with_capacity(capacity);
        let _ = serde_json::to_writer(&mut bytes, &answer);
        bytes.push(b'\n');
        let _ = write.write_all(&bytes).await;
        crate::credential::wipe(&mut bytes);
    }

    /// Whether a connector to a session's socket is proved to be the
    /// session's own: an isolated session's own socket and uid, or a
    /// verified process identity. Otherwise a stolen handle would be as good
    /// as the session, so the server serves nothing scoped to a workspace.
    fn credential_identity(&self) -> &'static str {
        #[cfg(test)]
        if let Some(forced) = *self.credential_identity_forced.lock().unwrap() {
            return if forced {
                crate::secret::IDENTITY_VERIFIED
            } else {
                crate::secret::IDENTITY_UNVERIFIED
            };
        }
        if self.config.isolated() || self.peer_identity.verified() {
            crate::secret::IDENTITY_VERIFIED
        } else {
            crate::secret::IDENTITY_UNVERIFIED
        }
    }

    fn redact_delivered(events: &Arc<Events>, values: &[crate::secret::Named]) {
        let exposed: Vec<(&str, &[u8])> = values
            .iter()
            .map(|v| (v.name.as_str(), v.value.expose().as_encoded_bytes()))
            .collect();
        events.redact(&exposed);
    }

    /// One bridge connection: a message to forward, or a subscription.
    /// `via` is the session whose own socket it came in on (136i), or none
    /// for the host's shared one.
    async fn bridge_connection(
        self: Arc<Self>,
        stream: crate::platform::ipc::Stream,
        via: Option<String>,
    ) {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
        // Who connected, asked before anything is read: the connector, even
        // if it hands the socket on (135b).
        let peer = Peer {
            process: self
                .peer_identity
                .verified()
                .then(|| crate::platform::peer::peer(&stream)),
            user: self.config.isolated().then(|| peer_uid(&stream)),
            via,
        };
        let (read, mut write) = tokio::io::split(stream);
        let mut line = String::new();
        let mut reader = tokio::io::BufReader::new(read.take(MCP_LINE_MAX));
        if reader.read_line(&mut line).await.is_err() {
            return;
        }
        if let Ok(report) = serde_json::from_str::<crate::harness::HarnessLine>(&line) {
            return self.harness_reported(report, peer).await;
        }
        if let Ok(report) = serde_json::from_str::<crate::harness::AttentionLine>(&line) {
            return self.attention_reported(report, peer).await;
        }
        if let Ok(report) = serde_json::from_str::<crate::harness::SignalLine>(&line) {
            return self.signal_reported(report, peer).await;
        }
        if let Ok(report) = serde_json::from_str::<crate::harness::ResultLine>(&line) {
            return self.result_reported(report, peer).await;
        }
        if let Ok(report) = serde_json::from_str::<crate::harness::DeniedLine>(&line) {
            return self.denied_reported(report, peer).await;
        }
        if let Ok(report) = serde_json::from_str::<crate::harness::SaidLine>(&line) {
            if let Some((session, events)) = self.hook_session(&report.handle, peer).await {
                self.said_reported(&session, &events, report.said).await;
            }
            return;
        }
        if let Ok(report) = serde_json::from_str::<crate::harness::TranscriptLine>(&line) {
            return self
                .transcript_reported(report, peer, &mut reader, write)
                .await;
        }
        if let Ok(report) = serde_json::from_str::<crate::harness::WakeLine>(&line) {
            return self.waiter(report, peer, write).await;
        }
        if let Ok(request) = serde_json::from_str::<crate::secret::SecretLine>(&line) {
            return self.secret_requested(request, peer, write).await;
        }
        let Ok(request) = serde_json::from_str::<crate::mcp::BridgeLine>(&line) else {
            return;
        };
        let send = |v: serde_json::Value| {
            let mut bytes = serde_json::to_vec(&v).unwrap_or_default();
            bytes.push(b'\n');
            bytes
        };
        let Some((session, connection)) =
            self.handles.resolve(&request.handle, &request.connection)
        else {
            let _ = write
                .write_all(&send(json!({"storm_error": "not_granted"})))
                .await;
            return;
        };
        if !self.admit(peer, &session, "bridge").await {
            let _ = write
                .write_all(&send(json!({"storm_error": "identity_mismatch"})))
                .await;
            return;
        }
        if request.subscribe {
            let (tx, mut rx) = tokio::sync::mpsc::channel(64);
            self.subscribers
                .lock()
                .unwrap()
                .entry((session, connection))
                .or_default()
                .push(tx);
            while let Some(v) = rx.recv().await {
                if write.write_all(&send(v)).await.is_err() {
                    break;
                }
            }
            return;
        }
        let Some(message) = request.message else {
            return;
        };
        // At most once: no link, no call — never queued, never retried.
        let response = if *self.link_up.borrow() {
            self.post_for_response(
                &format!("/v1/runtime/sessions/{session}/mcp/{connection}"),
                &*message,
                Some(MCP_FORWARD_TIMEOUT),
            )
            .await
            .ok()
            .filter(|r| r.status().is_success())
        } else {
            None
        };
        let Some(response) = response else {
            let _ = write
                .write_all(&send(json!({"storm_error": "storm_unreachable"})))
                .await;
            return;
        };
        // The server's lines go through as they arrive. If the stream breaks,
        // the bridge sees no final response and fails the call once.
        let mut body = response.bytes_stream();
        while let Some(Ok(chunk)) = body.next().await {
            if write.write_all(&chunk).await.is_err() {
                return;
            }
        }
    }
}

/// Who is at the other end of a bridge or harness connection, as the kernel
/// said when it was accepted.
struct Peer {
    /// The connecting process, on a host whose identity is `verified`.
    process: Option<io::Result<crate::platform::peer::Process>>,
    /// Its uid, on an isolated host.
    user: Option<io::Result<u32>>,
    /// The session whose own socket it came in on.
    via: Option<String>,
}

#[cfg(unix)]
fn peer_uid(stream: &crate::platform::ipc::Stream) -> io::Result<u32> {
    stream.peer_cred().map(|c| c.uid())
}

#[cfg(windows)]
fn peer_uid(_: &crate::platform::ipc::Stream) -> io::Result<u32> {
    Err(io::ErrorKind::Unsupported.into())
}

/// 135a's answer for one connection: any error, or no leader, refuses.
async fn verdict(
    peer: io::Result<crate::platform::peer::Process>,
    leader: Option<Arc<Leader>>,
) -> Result<(), crate::peer_identity::Mismatch> {
    use crate::peer_identity::Mismatch;
    match (peer, leader) {
        (Err(e), _) => Err(Mismatch::from(e)),
        (_, None) => Err(Mismatch::LeaderGone),
        (Ok(peer), Some(leader)) => {
            tokio::task::spawn_blocking(move || crate::peer_identity::check(&peer, &leader.process))
                .await
                .unwrap_or(Err(Mismatch::Error(io::ErrorKind::Other)))
        }
    }
}

/// 136i's answer on an isolated host: the session's own socket, the
/// session's leased user, and then, where identity is `verified`, 135b's
/// walk to the leader the helper handed back.
async fn isolated_verdict(
    peer: Peer,
    session: &str,
    leader: Option<Arc<Leader>>,
) -> Result<(), crate::peer_identity::Mismatch> {
    use crate::peer_identity::Mismatch;
    if peer.via.as_deref() != Some(session) {
        return Err(Mismatch::WrongSocket);
    }
    let Some(leader) = leader else {
        return Err(Mismatch::LeaderGone);
    };
    match (peer.user, leader.user) {
        (Some(Ok(uid)), Some(leased)) if uid == leased => {}
        (Some(Err(e)), _) => return Err(Mismatch::from(e)),
        _ => return Err(Mismatch::WrongUser),
    }
    match peer.process {
        Some(process) => verdict(process, Some(leader)).await,
        None => Ok(()),
    }
}

/// The host account's home, where Cursor and Command Code keep their own
/// config.
fn account_home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .context("HOME is not set")
}

fn status_json(end: Option<SessionEnd>) -> serde_json::Value {
    match end {
        None => json!({ "status": "running" }),
        Some(SessionEnd::Completed { exit_code }) => {
            json!({ "status": "completed", "exit_code": exit_code })
        }
        Some(SessionEnd::Stopped) => json!({ "status": "stopped" }),
        Some(SessionEnd::Failed(reason)) => {
            let signal = match reason {
                EndReason::Signal(n) => Some(n),
                _ => None,
            };
            json!({ "status": "failed", "end_reason": reason.as_str(), "signal": signal })
        }
    }
}

/// Writes `name` into `dir` as `0600`, through a temporary file and a rename,
/// with `dir` and its parent `0700`. Returns the file's path.
/// An image in a session's inbox, private to this account. On an isolated
/// host the session runs as another user, so the image is readable to
/// whoever can enter the inbox: the host and that session's group, which
/// the helper shared it with at `start` (136i). Its modes are never
/// tightened there, which would take the share back.
fn write_image(dir: &Path, name: &str, bytes: &[u8], isolated: bool) -> Result<String> {
    use std::io::Write;
    if isolated {
        if !dir.is_dir() {
            bail!("the session has no inbox");
        }
    } else {
        std::fs::create_dir_all(dir).context("creating the inbox")?;
        for d in [dir.parent(), Some(dir)].into_iter().flatten() {
            crate::platform::tighten_private_dir(d)?;
        }
    }
    let tmp = dir.join(format!(".{name}.tmp"));
    let _ = std::fs::remove_file(&tmp);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    let mut f = if isolated {
        crate::platform::open_readable(&tmp, &mut options)
    } else {
        crate::platform::open_private(&tmp, &mut options)
    }
    .context("creating the image file")?;
    f.write_all(bytes)?;
    f.sync_all()?;
    let path = dir.join(name);
    std::fs::rename(&tmp, &path)?;
    Ok(path.to_string_lossy().into_owned())
}

/// The first `running` report, with the session's start report merged in.
fn running_report(extra: &serde_json::Value) -> serde_json::Value {
    let mut body = json!({"status": "running"});
    if let (Some(body), Some(extra)) = (body.as_object_mut(), extra.as_object()) {
        for (k, v) in extra {
            body.insert(k.clone(), v.clone());
        }
    }
    body
}

/// A status body with the agent's own session id, once there is one.
fn with_harness(mut body: serde_json::Value, harness: Option<&str>) -> serde_json::Value {
    if let Some(id) = harness {
        body["harness_session"] = json!(id);
    }
    body
}

/// A status body with whether the agent's permission prompt waits, for a
/// session whose adapter reports it (134-9); unchanged for any other.
fn with_attention(mut body: serde_json::Value, events: &Events) -> serde_json::Value {
    if let Some(attention) = events.attention_now() {
        body["attention"] = json!(attention);
    }
    body
}

/// A status body with the agent's turn as its gated hooks said (144b), in
/// place of the title's, and where it came from; unchanged without one.
fn with_hook_activity(mut body: serde_json::Value, activity: Option<&str>) -> serde_json::Value {
    if let Some(activity) = activity {
        body["activity"] = json!(activity);
        body["activity_source"] = json!(crate::harness::PROVIDER_HOOK);
    }
    body
}

/// A status body with the program's own root record (decision 155, AM113),
/// and activity and attention from it while it is live; else unchanged,
/// the title's. A record that did not parse makes activity unknown (null),
/// never a guessed idle. The hooks' activity (144b) is left as it was, and
/// a live record governs the permission prompt. `msg=` and `title=` never
/// leave the host.
fn with_program_status(
    mut body: serde_json::Value,
    p: &crate::program_status::Report,
    hooks_said: bool,
) -> serde_json::Value {
    use crate::program_status::{SOURCE, Source};
    body["program_status"] = json!(p.root.as_ref().map(|r| json!({
        "state": r.state.as_str(),
        "kind": r.kind,
        "app": r.app,
    })));
    if p.source != Source::Title && !hooks_said {
        body["activity"] = json!(p.activity);
        body["activity_source"] = json!(SOURCE);
    }
    if p.source == Source::Program {
        match p.attention {
            Some(a) => {
                body["attention"] = json!(a);
                body["attention_source"] = json!(SOURCE);
            }
            None if body["attention"] == crate::harness::PERMISSION_PROMPT => {
                body["attention"] = serde_json::Value::Null;
            }
            None => {}
        }
    }
    body
}

/// A status body with the session's title and activity (D15 AM43). A null
/// title changes nothing on the server; it keeps the last name it had.
fn with_title(mut body: serde_json::Value, title: &Title) -> serde_json::Value {
    body["title"] = json!(title.name);
    body["activity"] = json!(title.activity);
    body
}

/// A status body with any terminal notices (OSC 9/777/99; decision 161,
/// AM126) queued since the last post, and how many the session's per-minute
/// cap dropped; unchanged with neither.
fn with_terminal_notices(
    mut body: serde_json::Value,
    notices: &[SeqNotice],
    dropped: u32,
) -> serde_json::Value {
    if !notices.is_empty() {
        body["terminal_notice"] = json!(notices);
    }
    if dropped > 0 {
        body["terminal_notice_dropped"] = json!(dropped);
    }
    body
}

/// Aborts a task when the scope that owns it ends.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn read_table(state_dir: &Path) -> SessionTable {
    std::fs::read(state_dir.join(SESSIONS_FILE))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// SIGKILL to every process of this account that carries the tag of one of
/// `died`: what a host that crashed, or was killed, left of its sessions.
/// Nothing else of the account's is touched (decision 151 N2). Returns how
/// many were signalled. On Windows a session's Job Object already ended
/// them when the host's handle closed (AM52).
fn end_survivors(died: &[String]) -> usize {
    #[cfg(unix)]
    {
        let mut ended = 0;
        for id in died.iter().filter(|id| !id.is_empty()) {
            for pid in crate::platform::tagged_processes(id).unwrap_or_default() {
                let Some(pid) = rustix::process::Pid::from_raw(pid) else {
                    continue;
                };
                if rustix::process::kill_process(pid, rustix::process::Signal::KILL).is_ok() {
                    ended += 1;
                }
            }
        }
        ended
    }
    #[cfg(windows)]
    {
        let _ = died;
        0
    }
}

/// Clears a session's armed waiter when that waiter lets go, unless a
/// newer one took over.
struct Disarm<'a>(&'a AtomicU64, u64);

impl Drop for Disarm<'_> {
    fn drop(&mut self) {
        let _ = self
            .0
            .compare_exchange(self.1, 0, Ordering::SeqCst, Ordering::SeqCst);
    }
}

/// Splits the first complete SSE event off `buf` (an event ends at a blank
/// line; `\r\n` is accepted). Returns the event and what remains.
fn split_event(buf: &[u8]) -> Option<(String, Vec<u8>)> {
    let text = std::str::from_utf8(buf).ok()?;
    let normalized = text.replace("\r\n", "\n");
    let at = normalized.find("\n\n")?;
    let event = normalized[..at].to_string();
    let rest = normalized.as_bytes()[at + 2..].to_vec();
    Some((event, rest))
}

/// The `data:` of an event, multi-line data joined with `\n`. Comments
/// (keepalives) and other fields are ignored.
fn event_data(event: &str) -> Option<String> {
    let lines: Vec<&str> = event
        .lines()
        .filter_map(|l| l.strip_prefix("data:"))
        .map(|d| d.strip_prefix(' ').unwrap_or(d))
        .collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notice(body: &str) -> Notice {
        Notice {
            title: None,
            body: body.into(),
            source_form: "osc9",
        }
    }

    /// 161-R1: at most [`NOTICE_CAP_PER_MINUTE`] notices a rolling minute;
    /// the rest are dropped and counted, and nothing is lost until `ack`.
    #[test]
    fn the_notice_queue_caps_per_minute_and_drops_are_counted() {
        let q = NoticeQueue::default();
        let t0 = Instant::now();
        let many: Vec<_> = (0..15).map(|i| notice(&i.to_string())).collect();
        q.push(many, t0);
        let (pending, dropped) = q.pending();
        assert_eq!(pending.len(), 10, "capped at the per-minute limit");
        assert_eq!(dropped, 5);
        assert_eq!(pending[0].body, "0", "the earliest are kept");

        // Still inside the same window: nothing new fits.
        q.push(vec![notice("extra")], t0 + Duration::from_secs(30));
        let (_, dropped) = q.pending();
        assert_eq!(dropped, 6);

        // A new window reopens the cap.
        q.push(vec![notice("next minute")], t0 + Duration::from_secs(61));
        let (pending, _) = q.pending();
        assert_eq!(pending.len(), 11);
        assert_eq!(pending.last().unwrap().body, "next minute");
    }

    #[test]
    fn acking_removes_only_what_was_sent_and_reported() {
        let q = NoticeQueue::default();
        let t0 = Instant::now();
        q.push((0..3).map(|i| notice(&i.to_string())).collect(), t0);
        q.push(vec![notice("over")], t0); // the 4th is still within the cap
        let (pending, dropped) = q.pending();
        assert_eq!(pending.len(), 4);
        assert_eq!(dropped, 0);

        // Only the first 2 were actually posted; more arrived meanwhile.
        q.push(vec![notice("meanwhile")], t0);
        q.ack(2, 0);
        let (pending, dropped) = q.pending();
        assert_eq!(
            pending.iter().map(|n| n.body.as_str()).collect::<Vec<_>>(),
            ["2", "over", "meanwhile"],
            "the acked ones are gone, the rest kept in order"
        );
        assert_eq!(dropped, 0);
    }

    /// A refused status post must not lose a notice: it stays queued for
    /// the next attempt.
    #[test]
    fn a_failed_post_keeps_the_notice_queued() {
        let q = NoticeQueue::default();
        q.push(vec![notice("one")], Instant::now());
        let (pending, _) = q.pending();
        assert_eq!(pending.len(), 1, "peeked, not consumed");
        let (pending_again, _) = q.pending();
        assert_eq!(pending_again.len(), 1, "still there until acked");
    }

    /// 161-R1 fix 2: `seq` is assigned once, at `push`, so a lost response
    /// and the resend it provokes carry the same `seq`s — the server's
    /// `UNIQUE` key makes the replay a no-op.
    #[test]
    fn a_lost_response_and_its_resend_carry_the_same_seqs() {
        let q = NoticeQueue::default();
        q.push(vec![notice("one"), notice("two")], Instant::now());
        let (first, _) = q.pending();
        let (resend, _) = q.pending();
        assert_eq!(
            first.iter().map(|n| n.seq).collect::<Vec<_>>(),
            resend.iter().map(|n| n.seq).collect::<Vec<_>>()
        );
        assert_eq!((first[0].seq, first[1].seq), (1, 2));
    }

    /// A stand-in server that answers every POST `200 {}` and records it.
    /// Sessions (lowercased, as the recording server sees paths) whose
    /// start the recording server answers as Storm does one it gave up on.
    static UNWANTED_STARTS: Mutex<Vec<String>> = Mutex::new(Vec::new());
    /// Sessions (lowercased) whose output posts are answered 100 ms late.
    static SLOW_OUTPUT: Mutex<Vec<String>> = Mutex::new(Vec::new());

    async fn recording_server() -> (String, Arc<Mutex<Vec<(String, serde_json::Value)>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut conn, _)) = listener.accept().await else {
                    return;
                };
                let record = record.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    loop {
                        // One request: headers, then content-length bytes.
                        let head_end = loop {
                            if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                break at + 4;
                            }
                            let mut chunk = [0u8; 4096];
                            match conn.read(&mut chunk).await {
                                Ok(0) | Err(_) => return,
                                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                            }
                        };
                        let head = String::from_utf8_lossy(&buf[..head_end]).to_lowercase();
                        let path = head.split_whitespace().nth(1).unwrap_or("").to_string();
                        let len: usize = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse().ok())
                            .unwrap_or(0);
                        while buf.len() < head_end + len {
                            let mut chunk = [0u8; 4096];
                            match conn.read(&mut chunk).await {
                                Ok(0) | Err(_) => return,
                                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                            }
                        }
                        let body = serde_json::from_slice(&buf[head_end..head_end + len])
                            .unwrap_or(serde_json::Value::Null);
                        buf.drain(..head_end + len);
                        let unwanted = body["status"] == "starting"
                            && UNWANTED_STARTS
                                .lock()
                                .unwrap()
                                .iter()
                                .any(|id| path.ends_with(&format!("/sessions/{id}/status")));
                        let slow =
                            SLOW_OUTPUT.lock().unwrap().iter().any(|id| {
                                path.ends_with(&format!("/sessions/{id}/terminal/output"))
                            });
                        record.lock().unwrap().push((path, body));
                        if slow {
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                        let reply: &[u8] = if unwanted {
                            b"HTTP/1.1 409 Conflict\r\ncontent-type: application/json\r\ncontent-length: 26\r\n\r\n{\"error\":\"start_unwanted\"}"
                        } else {
                            b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 2\r\n\r\n{}"
                        };
                        if conn.write_all(reply).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        (url, seen)
    }

    #[cfg(unix)]
    fn alive(pid: i32) -> bool {
        rustix::process::test_kill_process(rustix::process::Pid::from_raw(pid).unwrap()).is_ok()
    }

    #[test]
    fn a_staged_image_is_private_and_whole() {
        let state = tempfile::tempdir().unwrap();
        let inbox = state.path().join("sessions/ags_X/inbox");
        let path = write_image(&inbox, "img_A.png", b"\x89PNG", false).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"\x89PNG");
        crate::platform::assert_private(std::path::Path::new(&path), 0o600);
        crate::platform::assert_private(&inbox, 0o700);
        crate::platform::assert_private(inbox.parent().unwrap(), 0o700);
        let left: Vec<_> = std::fs::read_dir(&inbox).unwrap().collect();
        assert_eq!(left.len(), 1, "no temporary file left");
    }

    /// D15 AM46: an image that does not match what the server announced is
    /// not staged, and the server is told why.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(unix)]
    async fn a_damaged_image_is_reported_not_staged() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let (url, seen) = recording_server().await;
        let state = tempfile::tempdir().unwrap();
        let roots = tempfile::tempdir().unwrap();
        std::fs::create_dir(roots.path().join("w")).unwrap();
        let key = HostKey::generate();
        key.save(state.path()).unwrap();
        HostConfig {
            server_url: url,
            server_id: "srv_TEST".into(),
            server_pubkey: HostKey::generate().public_key_b64(),
            host_id: "hst_TEST".into(),
            key_id: key.key_id.clone(),
        }
        .save(state.path())
        .unwrap();
        let config: RuntimeConfig = toml::from_str(&format!(
            "workspace_roots = [{:?}]\n[[providers]]\nid = \"shell\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"exec sleep 1000\"]\n",
            roots.path().display().to_string(),
        ))
        .unwrap();
        let host = Host::new(state.path(), config).unwrap();
        *host.token.write().await = Some("sht_test".into());
        host.link_up.send_replace(true);
        host.clone()
            .handle(Command::Start {
                session: "ags_IMG".into(),
                workspace: "w".into(),
                provider: "shell".into(),
                interaction: Some("terminal".into()),
                terminal: Size { cols: 80, rows: 24 },
                mcp: Vec::new(),
                context: false,
                resume: None,
                provider_credential: None,
                credentials: None,
                model: None,
                permission_mode: None,
                spawn: false,
                resumed_from: None,
                child_of: None,
                cwd: None,
                typed_input: None,
                terminal_brightness: None,
            })
            .await;
        // The recording server answers every request with `{}`: two bytes
        // that are not the image announced.
        host.clone()
            .handle(Command::TerminalImage {
                session: "ags_IMG".into(),
                image: "img_ABC".into(),
                size: 4,
                blake3: blake3::hash(b"\x89PNG").to_hex().to_string(),
                ext: "png".into(),
            })
            .await;
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let report = loop {
            let found = seen
                .lock()
                .unwrap()
                .iter()
                .find(|(p, b)| {
                    p.ends_with("/terminal/images/img_abc")
                        && b.is_object()
                        && !b.as_object().unwrap().is_empty()
                })
                .map(|(_, b)| b.clone());
            if let Some(b) = found {
                break b;
            }
            assert!(std::time::Instant::now() < deadline, "no report");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert!(
            report["failed"].as_str().unwrap().contains("damaged"),
            "{report}"
        );
        assert!(
            !crate::mcp::session_dir(state.path(), "ags_IMG")
                .join(INBOX)
                .join("img_ABC.png")
                .exists()
        );

        // An id that could leave the inbox is refused before any fetch.
        let err = host
            .fetch_image("ags_IMG", "img_../../x", 4, "h", "png")
            .await
            .unwrap_err();
        assert!(format!("{err}").contains("not an image"), "{err}");
        host.shutdown(Duration::from_millis(200)).await;
    }

    /// A host whose `shell` is `/bin/sh -c script`, and a start for it.
    #[cfg(target_os = "linux")]
    async fn shell_host(script: &str) -> (Arc<Host>, tempfile::TempDir, tempfile::TempDir) {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let (url, _seen) = recording_server().await;
        let state = tempfile::tempdir().unwrap();
        let roots = tempfile::tempdir().unwrap();
        std::fs::create_dir(roots.path().join("w")).unwrap();
        let key = HostKey::generate();
        key.save(state.path()).unwrap();
        HostConfig {
            server_url: url,
            server_id: "srv_TEST".into(),
            server_pubkey: HostKey::generate().public_key_b64(),
            host_id: "hst_TEST".into(),
            key_id: key.key_id.clone(),
        }
        .save(state.path())
        .unwrap();
        let config: RuntimeConfig = toml::from_str(&format!(
            "workspace_roots = [{:?}]\n[[providers]]\nid = \"shell\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", {script:?}]\n",
            roots.path().display().to_string(),
        ))
        .unwrap();
        let host = Host::new(state.path(), config).unwrap();
        *host.token.write().await = Some("sht_test".into());
        host.link_up.send_replace(true);
        (host, state, roots)
    }

    #[cfg(target_os = "linux")]
    fn typed_start(session: &str, provider: &str, typed_input: &str) -> Command {
        Command::Start {
            session: session.into(),
            workspace: "w".into(),
            provider: provider.into(),
            interaction: Some("terminal".into()),
            terminal: Size { cols: 80, rows: 24 },
            mcp: Vec::new(),
            context: false,
            resume: None,
            provider_credential: None,
            credentials: None,
            model: None,
            permission_mode: None,
            spawn: false,
            resumed_from: None,
            child_of: None,
            cwd: None,
            typed_input: Some(typed_input.into()),
            terminal_brightness: None,
        }
    }

    /// 171-8: a start's terminal brightness is the session's `COLORFGBG`,
    /// and a start without one, or with a word the host does not know,
    /// sets none.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(target_os = "linux")]
    async fn a_starts_terminal_brightness_is_its_colorfgbg() {
        let out = tempfile::tempdir().unwrap();
        let o = out.path().display();
        let script = format!(
            "echo \"${{COLORFGBG-unset}}\" > {o}/$STORM_RUNTIME_SESSION.tmp; \
             mv {o}/$STORM_RUNTIME_SESSION.tmp {o}/$STORM_RUNTIME_SESSION; sleep 1000"
        );
        let (host, _state, _roots) = shell_host(&script).await;
        for (id, brightness, said) in [
            ("ags_LIGHT", Some("light"), "0;15"),
            ("ags_DARK", Some("dark"), "15;0"),
            ("ags_NONE", None, "unset"),
            ("ags_SEPIA", Some("sepia"), "unset"),
        ] {
            let mut start = typed_start(id, "shell", "");
            if let Command::Start {
                typed_input,
                terminal_brightness,
                ..
            } = &mut start
            {
                *typed_input = None;
                *terminal_brightness = brightness.map(Into::into);
            }
            host.clone().handle(start).await;
            let file = out.path().join(id);
            wait_for("the shell to say its COLORFGBG", || file.exists()).await;
            assert_eq!(std::fs::read_to_string(&file).unwrap().trim(), said, "{id}");
            host.clone()
                .handle(Command::End { session: id.into() })
                .await;
        }
    }

    /// 153-S3: a Shell's line is typed into its terminal after the shell's
    /// first output has gone quiet, with no Enter after it, and it is in
    /// neither the argv nor the environment of the session's processes.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(target_os = "linux")]
    async fn a_shells_line_is_typed_once_it_is_ready_and_never_run() {
        let out = tempfile::tempdir().unwrap();
        let o = out.path().display();
        // Echo stays on until the prompt: a line typed too early would be
        // echoed before it.
        let script = format!(
            "echo $$ > {o}/pid; sleep 0.5; stty raw -echo; printf 'ready> '; \
             timeout --foreground 2 cat > {o}/typed; touch {o}/done; sleep 1000; :"
        );
        let (host, _state, _roots) = shell_host(&script).await;
        let line = "claude auth login # 153-S3-MARKER";
        host.clone()
            .handle(typed_start("ags_TYPED", "shell", line))
            .await;
        let s = host.session("ags_TYPED").expect("the shell started");
        wait_for("the shell to read its line", || {
            out.path().join("done").exists()
        })
        .await;
        assert_eq!(
            std::fs::read(out.path().join("typed")).unwrap(),
            line.as_bytes(),
            "exactly the line, and no Enter after it"
        );
        let shown = match s.events.ring.lock().unwrap().read(0, 1 << 20) {
            crate::scrollback::Read::Data { bytes, .. } => {
                String::from_utf8_lossy(&bytes).into_owned()
            }
            other => panic!("{other:?}"),
        };
        assert!(shown.contains("ready> "), "{shown:?}");
        assert!(
            !shown.contains("153-S3-MARKER"),
            "typed before the prompt: {shown:?}"
        );

        let pid = std::fs::read_to_string(out.path().join("pid")).unwrap();
        let pid = pid.trim();
        let children = || {
            std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children")).unwrap_or_default()
        };
        wait_for("the leader's sleep", || !children().trim().is_empty()).await;
        let children = children();
        let pids: Vec<&str> = std::iter::once(pid)
            .chain(children.split_whitespace())
            .collect();
        for p in pids {
            for what in ["cmdline", "environ"] {
                let bytes = std::fs::read(format!("/proc/{p}/{what}")).unwrap();
                assert!(
                    !String::from_utf8_lossy(&bytes).contains("153-S3-MARKER"),
                    "the line is in {p}'s {what}"
                );
            }
        }
        host.shutdown(Duration::from_millis(200)).await;
    }

    /// 153-S3: the host checks the line again. One for any other provider,
    /// or with a newline in it, fails the start and nothing runs.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(target_os = "linux")]
    async fn a_line_for_an_agent_or_with_a_newline_fails_the_start() {
        let (host, _state, _roots) = shell_host("exec sleep 1000").await;
        for (session, provider, line) in [
            ("ags_NEWLINE", "shell", "ls\n"),
            ("ags_CR", "shell", "ls\r"),
            ("ags_ESC", "shell", "\u{1b}[201~ls"),
            ("ags_LONG", "shell", &"a".repeat(1025)),
            ("ags_AGENT", "claude-code", "claude auth login"),
        ] {
            host.clone()
                .handle(typed_start(session, provider, line))
                .await;
            assert!(host.session(session).is_none(), "{session} started");
        }
        host.clone()
            .handle(typed_start("ags_OK", "shell", "ls"))
            .await;
        assert!(host.session("ags_OK").is_some());
        host.shutdown(Duration::from_millis(200)).await;
    }

    #[tokio::test]
    async fn the_host_says_it_types() {
        let (host, ..) = test_host(vec![Arc::new(crate::fake::FakeProvider::new())]).await;
        assert_eq!(host.capabilities()["typed_input"], true);
    }

    /// A host whose `claude-code` and `opencode` are `/bin/sh` running
    /// `script` (the launch's own arguments follow as `$0`, `$1`, …).
    #[cfg(unix)]
    async fn harness_host(
        script: &str,
    ) -> (
        Arc<Host>,
        Arc<Mutex<Vec<(String, serde_json::Value)>>>,
        tempfile::TempDir,
        tempfile::TempDir,
    ) {
        harness_host_with(script, "").await
    }

    /// [`harness_host`] with `settings` at the top of its `runtime.toml`.
    #[cfg(unix)]
    async fn harness_host_with(
        script: &str,
        settings: &str,
    ) -> (
        Arc<Host>,
        Arc<Mutex<Vec<(String, serde_json::Value)>>>,
        tempfile::TempDir,
        tempfile::TempDir,
    ) {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let (url, seen) = recording_server().await;
        let state = tempfile::tempdir().unwrap();
        let roots = tempfile::tempdir().unwrap();
        std::fs::create_dir(roots.path().join("w")).unwrap();
        let key = HostKey::generate();
        key.save(state.path()).unwrap();
        HostConfig {
            server_url: url,
            server_id: "srv_TEST".into(),
            server_pubkey: HostKey::generate().public_key_b64(),
            host_id: "hst_TEST".into(),
            key_id: key.key_id.clone(),
        }
        .save(state.path())
        .unwrap();
        // Never the account's own Codex home from a test.
        let mut toml = format!(
            "{settings}\ncodex_home = \"storm\"\nworkspace_roots = [{:?}]\n",
            roots.path().display().to_string()
        );
        for id in ["claude-code", "opencode", "codex"] {
            toml.push_str(&format!(
                "[[providers]]\nid = {id:?}\ncommand = \"/bin/sh\"\nargs = [\"-c\", {script:?}]\n"
            ));
        }
        let host = Host::new(state.path(), toml::from_str(&toml).unwrap()).unwrap();
        let listener = host.bind_socket().unwrap();
        tokio::spawn(host.clone().serve_socket(listener, None));
        *host.token.write().await = Some("sht_test".into());
        host.link_up.send_replace(true);
        (host, seen, state, roots)
    }

    #[cfg(unix)]
    fn harness_start(
        session: &str,
        provider: &str,
        resume: Option<&str>,
        context: bool,
    ) -> Command {
        Command::Start {
            session: session.into(),
            workspace: "w".into(),
            provider: provider.into(),
            interaction: Some("terminal".into()),
            terminal: Size {
                cols: 200,
                rows: 24,
            },
            mcp: Vec::new(),
            context,
            resume: resume.map(str::to_string),
            provider_credential: None,
            credentials: None,
            model: None,
            permission_mode: None,
            spawn: false,
            resumed_from: None,
            child_of: None,
            cwd: None,
            typed_input: None,
            terminal_brightness: None,
        }
    }

    #[cfg(unix)]
    async fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !ok() {
            assert!(std::time::Instant::now() < deadline, "never saw {what}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    #[cfg(unix)]
    fn harness_posts(seen: &Mutex<Vec<(String, serde_json::Value)>>, session: &str) -> Vec<String> {
        seen.lock()
            .unwrap()
            .iter()
            .filter(|(p, _)| p.ends_with(&format!("/{session}/status")))
            .filter_map(|(_, b)| b["harness_session"].as_str().map(str::to_string))
            .collect()
    }

    /// A command for a session's script that runs [`identity_probe`] as one
    /// of the session's own processes: `exec` makes it the leader itself.
    #[cfg(unix)]
    fn probe(mode: &str, exec: bool) -> String {
        format!(
            "STORM_PROBE='{mode}' {}'{}' --exact host::tests::identity_probe --nocapture -q --test-threads=1 >/dev/null 2>&1",
            if exec { "exec " } else { "" },
            std::env::current_exe().unwrap().display()
        )
    }

    #[cfg(unix)]
    fn rerun_probe(mode: String) -> std::process::Child {
        std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "host::tests::identity_probe",
                "--nocapture",
                "-q",
                "--test-threads=1",
            ])
            .env("STORM_PROBE", mode)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap()
    }

    #[cfg(unix)]
    fn wait_for_new_parent(was: u32) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::os::unix::process::parent_id() == was {
            assert!(std::time::Instant::now() < deadline, "never re-parented");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Not a test: the process a session's script starts to reach its host
    /// the way a hook, a tool command or a stray would (decision 135). It
    /// does nothing unless `STORM_PROBE` names what to do.
    #[cfg(unix)]
    #[test]
    fn identity_probe() {
        use std::io::{Read, Write};
        use std::os::fd::{AsRawFd, FromRawFd};
        let Ok(mode) = std::env::var("STORM_PROBE") else {
            return;
        };
        let (verb, arg) = mode.split_once(' ').unwrap_or((&mode, ""));
        let socket = || std::env::var_os(crate::mcp::SOCKET_ENV).unwrap();
        let handle = || std::env::var(crate::harness::HANDLE_ENV).unwrap();
        let line = |handle: String, id: &str| {
            let mut l = serde_json::to_vec(&crate::harness::HarnessLine {
                handle,
                harness_session: id.into(),
            })
            .unwrap();
            l.push(b'\n');
            l
        };
        match verb {
            // A hook: the session's own process, with its own handle.
            "send" => crate::harness::send(socket(), handle(), arg.into()).unwrap(),
            // A permission prompt hook (134-9), with its own handle.
            "attend" => crate::harness::send_attention(socket(), handle(), arg.into()).unwrap(),
            // 144b's signal hook, with its own handle.
            "signal" => crate::harness::send_line(
                socket(),
                &crate::harness::SignalLine {
                    handle: handle(),
                    signal: arg.into(),
                },
            )
            .unwrap(),
            // 145c's final message, with its own handle.
            "result" => crate::harness::send_line(
                socket(),
                &crate::harness::ResultLine {
                    handle: handle(),
                    final_message: arg.into(),
                    usage: Some(crate::harness::Usage {
                        input_tokens: Some(12),
                        output_tokens: Some(3),
                        ..Default::default()
                    }),
                },
            )
            .unwrap(),
            // 148b's denial, with its own handle.
            "deny" => crate::harness::send_line(
                socket(),
                &crate::harness::DeniedLine {
                    handle: handle(),
                    denied: crate::harness::Denial {
                        tool: "Bash".into(),
                        detail: arg.into(),
                    },
                },
            )
            .unwrap(),
            // 145g's words, as OpenCode's plugin sends them.
            "say" => crate::harness::send_line(
                socket(),
                &crate::harness::SaidLine {
                    handle: handle(),
                    said: vec![arg.into()],
                },
            )
            .unwrap(),
            // 145g's words, as Claude Code's hook reads its transcript `arg`.
            "transcript" => crate::harness::said_from_transcript(
                socket(),
                handle(),
                std::path::Path::new(arg),
                crate::harness::Settle::Now,
            )
            .unwrap(),
            // 144c's waker: the host's answer goes to the file `arg`.
            "wake" => {
                let mut line = serde_json::to_vec(&crate::harness::WakeLine {
                    handle: handle(),
                    wake: "Stop".into(),
                })
                .unwrap();
                line.push(b'\n');
                let mut stream = crate::platform::ipc::connect_blocking(&socket()).unwrap();
                stream.write_all(&line).unwrap();
                let answer = stream.read_line(4096).unwrap_or_default();
                std::fs::write(format!("{arg}.tmp"), answer).unwrap();
                std::fs::rename(format!("{arg}.tmp"), arg).unwrap();
            }
            "attend-as" => {
                let (h, kind) = arg.split_once(' ').unwrap();
                crate::harness::send_attention(socket(), h.into(), kind.into()).unwrap()
            }
            // With the handle in file `arg` (another session's, say), or a
            // literal one when there is no such file.
            "as" => {
                let (h, id) = arg.split_once(' ').unwrap();
                let h = std::fs::read_to_string(h).unwrap_or_else(|_| h.to_string());
                crate::harness::send(socket(), h, id.into()).unwrap()
            }
            // A tool command: a new process session, still a descendant.
            "setsid" => {
                rustix::process::setsid().unwrap();
                crate::harness::send(socket(), handle(), arg.into()).unwrap()
            }
            // A detached shell: leaves the tree, then reports.
            "detach" => {
                rerun_probe(format!("orphan {} {arg}", std::process::id()));
                std::process::exit(0);
            }
            "orphan" => {
                let (parent, id) = arg.split_once(' ').unwrap();
                wait_for_new_parent(parent.parse().unwrap());
                crate::harness::send(socket(), handle(), id.into()).unwrap()
            }
            // An exited connector: connect, hand the socket to a child that
            // outlives this process, and let the child write.
            "handoff" => {
                let stream = std::os::unix::net::UnixStream::connect(socket()).unwrap();
                rustix::io::fcntl_setfd(&stream, rustix::io::FdFlags::empty()).unwrap();
                rerun_probe(format!(
                    "heir {} {} {arg}",
                    stream.as_raw_fd(),
                    std::process::id()
                ));
                std::process::exit(0);
            }
            "heir" => {
                let mut parts = arg.splitn(3, ' ');
                let fd: i32 = parts.next().unwrap().parse().unwrap();
                let parent: u32 = parts.next().unwrap().parse().unwrap();
                let id = parts.next().unwrap();
                wait_for_new_parent(parent);
                // SAFETY: the parent left this descriptor open for us.
                let mut stream = unsafe { std::os::unix::net::UnixStream::from_raw_fd(fd) };
                stream.write_all(&line(handle(), id)).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                let _ = stream.read(&mut [0u8; 64]);
            }
            // The session's bridge: one call through its own MCP config,
            // the answer written to a file.
            "bridge" => {
                let config = std::env::var("STORM_PROBE_CONFIG").unwrap();
                let config: serde_json::Value =
                    serde_json::from_slice(&std::fs::read(config).unwrap()).unwrap();
                let (_, server) = config["mcpServers"]
                    .as_object()
                    .unwrap()
                    .iter()
                    .next()
                    .unwrap();
                let env = &server["env"];
                let mut stream = std::os::unix::net::UnixStream::connect(
                    env[crate::mcp::SOCKET_ENV].as_str().unwrap(),
                )
                .unwrap();
                let mut request = serde_json::to_vec(&json!({
                    "handle": env[crate::mcp::HANDLE_ENV],
                    "connection": server["args"][1],
                    "message": {"jsonrpc": "2.0", "id": 1, "method": "ping"},
                }))
                .unwrap();
                request.push(b'\n');
                stream.write_all(&request).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                let mut answer = String::new();
                let _ = stream.read_to_string(&mut answer);
                std::fs::write("answer", answer).unwrap();
            }
            other => panic!("no probe {other:?}"),
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn refusals(host: &Host, session: &str) -> Vec<(&'static str, &'static str)> {
        host.refused
            .lock()
            .unwrap()
            .iter()
            .filter(|(s, _, _)| s == session)
            .map(|(_, kind, why)| (*kind, *why))
            .collect()
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn harness_id(host: &Host, session: &str) -> Option<String> {
        host.session(session)?
            .events
            .harness
            .lock()
            .unwrap()
            .clone()
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn handle_of(host: &Host, session: &str) -> String {
        host.harness_handles
            .lock()
            .unwrap()
            .iter()
            .find(|(_, (s, _, _))| s == session)
            .map(|(h, _)| h.clone())
            .unwrap()
    }

    /// A script that does `cases` by session id, then stays up.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn by_session(cases: &[(&str, String)]) -> String {
        let arms: String = cases
            .iter()
            .map(|(session, cmd)| format!("{session}) {cmd};; "))
            .collect();
        format!(
            "while [ ! -e go ]; do sleep 0.05; done; \
             case \"$STORM_RUNTIME_SESSION\" in {arms}esac; exec sleep 1000"
        )
    }

    /// G-135-1, accepted: the session's own processes — its leader, a hook
    /// under it, and a tool command in a process session of its own.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    async fn g_135_1_the_sessions_own_processes_are_accepted() {
        let ids = [
            ("ags_LEAD", "11111111-1111-4111-8111-111111111111"),
            ("ags_HOOK", "22222222-2222-4222-8222-222222222222"),
            ("ags_TOOL", "33333333-3333-4333-8333-333333333333"),
        ];
        let script = by_session(&[
            (ids[0].0, probe(&format!("send {}", ids[0].1), true)),
            (ids[1].0, probe(&format!("send {}", ids[1].1), false)),
            (
                ids[2].0,
                format!(
                    "/bin/sh -c \"{}\"",
                    probe(&format!("setsid {}", ids[2].1), false)
                ),
            ),
        ]);
        let (host, seen, _state, roots) = harness_host(&script).await;
        assert!(
            host.peer_identity.verified(),
            "{:?}",
            host.peer_identity.report()
        );
        assert_eq!(host.capabilities()["identity"]["state"], "verified");
        for (session, _) in ids {
            host.clone()
                .handle(harness_start(session, "claude-code", None, false))
                .await;
        }
        std::fs::write(roots.path().join("w").join("go"), "").unwrap();
        for (session, id) in ids {
            // The leader's session ends with it, so its report is read
            // from what was posted.
            wait_for(&format!("{session}'s report"), || {
                harness_posts(&seen, &session.to_lowercase()).contains(&id.to_string())
            })
            .await;
            assert_eq!(refusals(&host, session), [], "{session}");
        }
        host.shutdown(Duration::from_millis(200)).await;
    }

    /// G-135-1, refused and audited: a real handle from outside the session
    /// — the host's own process, another session's, a detached shell's — and
    /// a connector that exited and left its socket to a child. None of them
    /// changes a session's id.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    async fn g_135_1_a_real_handle_from_outside_the_session_is_refused() {
        let id = "44444444-4444-4444-8444-444444444444";
        let script = by_session(&[
            ("ags_OTHER", probe(&format!("as victim {id}"), false)),
            ("ags_DETACH", probe(&format!("detach {id}"), false)),
            ("ags_HANDOFF", probe(&format!("handoff {id}"), false)),
        ]);
        let (host, _seen, state, roots) = harness_host(&script).await;
        assert!(host.peer_identity.verified());
        let sessions = ["ags_VICTIM", "ags_OTHER", "ags_DETACH", "ags_HANDOFF"];
        for session in sessions {
            host.clone()
                .handle(harness_start(session, "claude-code", None, false))
                .await;
        }
        let before: Vec<_> = sessions.iter().map(|s| harness_id(&host, s)).collect();
        let victim = handle_of(&host, "ags_VICTIM");
        std::fs::write(roots.path().join("w").join("victim"), &victim).unwrap();

        // The host's own process — no session's — with the real handle.
        let socket = crate::mcp::socket_path(state.path());
        let h = victim.clone();
        tokio::task::spawn_blocking(move || crate::harness::send(&socket, h, id.into()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(refusals(&host, "ags_VICTIM"), [("harness", "reached_host")]);

        std::fs::write(roots.path().join("w").join("go"), "").unwrap();
        wait_for("another session's process refused", || {
            refusals(&host, "ags_VICTIM").len() == 2
        })
        .await;
        assert_eq!(
            refusals(&host, "ags_VICTIM")[1],
            ("harness", "reached_host")
        );
        for (session, why) in [
            ("ags_DETACH", "reached_init"),
            ("ags_HANDOFF", "peer_exited"),
        ] {
            wait_for(&format!("{session} refused"), || {
                !refusals(&host, session).is_empty()
            })
            .await;
            assert_eq!(refusals(&host, session), [("harness", why)], "{session}");
        }
        let after: Vec<_> = sessions.iter().map(|s| harness_id(&host, s)).collect();
        assert_eq!(after, before);
        host.shutdown(Duration::from_millis(200)).await;
    }

    /// 135a: a handle whose session has no leader on record — none was ever
    /// started, or it has gone — takes nothing, whoever sends it.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    async fn a_session_without_a_leader_takes_no_connection() {
        let (host, _seen, state, _roots) = harness_host("exec sleep 1000").await;
        let events = Arc::new(Events::new(
            64,
            false,
            crate::harness::Hooks::default(),
            false,
        ));
        host.harness_handles.lock().unwrap().insert(
            "h_ORPHAN".into(),
            ("ags_NOLEAD".into(), "claude-code".into(), events.clone()),
        );
        let socket = crate::mcp::socket_path(state.path());
        let id = "66666666-6666-4666-8666-666666666666";
        tokio::task::spawn_blocking(move || {
            crate::harness::send(&socket, "h_ORPHAN".into(), id.into())
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(refusals(&host, "ags_NOLEAD"), [("harness", "leader_gone")]);
        assert_eq!(*events.harness.lock().unwrap(), None);
        host.shutdown(Duration::from_millis(200)).await;
    }

    /// 135a: a connector the kernel would not name is refused like any other
    /// failure, never waved through.
    #[tokio::test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    async fn a_peer_that_cannot_be_read_is_refused() {
        let me = Arc::new(Leader {
            process: crate::platform::peer::Process::open(std::process::id() as i32).unwrap(),
            user: None,
        });
        let r = verdict(Err(io::ErrorKind::InvalidInput.into()), Some(me)).await;
        assert_eq!(r.unwrap_err().as_str(), "error");
    }

    /// 135d: a precondition that stops holding while the host runs drops it
    /// to `unavailable` at once, and the server is told straight away.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    async fn a_lost_precondition_downgrades_the_host_at_once() {
        let (host, seen, _state, _roots) = harness_host("exec sleep 1000").await;
        assert!(host.peer_identity.verified());
        let mechanism = host.peer_identity.report().mechanism;
        host.refuse(
            "ags_X",
            "bridge",
            crate::peer_identity::Mismatch::Precondition("ptrace_scope"),
        )
        .await;
        assert!(!host.peer_identity.verified());
        let inventory = seen
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(p, _)| p.ends_with("/inventory"))
            .map(|(_, b)| b.clone())
            .expect("an inventory was posted");
        assert_eq!(
            inventory["identity"],
            json!({"state": "unavailable", "mechanism": mechanism, "reason": "ptrace_scope"})
        );
        host.shutdown(Duration::from_millis(200)).await;
    }

    /// G-135-1 for a bridge line: the session's own call is forwarded; the
    /// same handle from outside is answered `identity_mismatch`, audited,
    /// and never reaches the server.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    async fn g_135_1_a_bridge_line_from_outside_is_never_forwarded() {
        use std::io::{Read, Write};
        // The probe finds the session's MCP config in its own arguments.
        let script =
            "for a in \"$0\" \"$@\"; do [ \"$prev\" = --mcp-config ] && cfg=$a; prev=$a; done; \
             while [ ! -e go ]; do sleep 0.05; done; "
                .to_string()
                + &probe("bridge", false)
                    .replace("STORM_PROBE=", "STORM_PROBE_CONFIG=\"$cfg\" STORM_PROBE=")
                + "; exec sleep 1000";
        let (host, seen, _state, roots) = harness_host(&script).await;
        let mut start = harness_start("ags_BRIDGE", "claude-code", None, false);
        if let Command::Start { mcp, .. } = &mut start {
            mcp.push(crate::mcp::McpGrant {
                id: "con_NOTES".into(),
                slug: "notes".into(),
                plugin_origin: None,
            });
        }
        host.clone().handle(start).await;
        let forwarded = || {
            seen.lock()
                .unwrap()
                .iter()
                .filter(|(p, _)| p.ends_with("/sessions/ags_bridge/mcp/con_notes"))
                .count()
        };
        std::fs::write(roots.path().join("w").join("go"), "").unwrap();
        let answer = roots.path().join("w").join("answer");
        wait_for("the session's own call", || answer.exists()).await;
        assert_eq!(std::fs::read_to_string(&answer).unwrap(), "{}");
        assert_eq!(forwarded(), 1);

        // Its handle, read from its config, presented from outside.
        let config_path = crate::mcp::session_dir(&host.state_dir, "ags_BRIDGE").join("mcp.json");
        let config: serde_json::Value =
            serde_json::from_slice(&std::fs::read(config_path).unwrap()).unwrap();
        let env = config["mcpServers"]["notes"]["env"].clone();
        let reply = tokio::task::spawn_blocking(move || {
            let mut stream = std::os::unix::net::UnixStream::connect(
                env[crate::mcp::SOCKET_ENV].as_str().unwrap(),
            )
            .unwrap();
            let line = json!({
                "handle": env[crate::mcp::HANDLE_ENV],
                "connection": "notes",
                "message": {"jsonrpc": "2.0", "id": 2, "method": "ping"},
            });
            stream.write_all(format!("{line}\n").as_bytes()).unwrap();
            let mut reply = String::new();
            stream.read_to_string(&mut reply).unwrap();
            reply
        })
        .await
        .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&reply).unwrap(),
            json!({"storm_error": "identity_mismatch"})
        );
        assert_eq!(forwarded(), 1);
        assert_eq!(refusals(&host, "ags_BRIDGE"), [("bridge", "reached_host")]);
        // The server is told, for its audit row (135-2); never the handle.
        let told: Vec<serde_json::Value> = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(p, _)| p.ends_with("/sessions/ags_bridge/identity-refused"))
            .map(|(_, b)| b.clone())
            .collect();
        assert_eq!(
            told,
            [json!({"connection": "bridge", "reason": "reached_host"})]
        );
        host.shutdown(Duration::from_millis(200)).await;
    }

    /// G-135-3: a host that is not `verified` is handle-only, as before —
    /// it says so, and a line from outside still goes through.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(unix)]
    async fn an_unverified_host_is_handle_only_and_says_why() {
        let (host, _seen, state, _roots) = harness_host("exec sleep 1000").await;
        host.peer_identity.downgrade("ptrace_scope");
        let caps = host.capabilities();
        assert_eq!(caps["identity"]["state"], "unavailable");
        assert!(caps["identity"]["reason"].is_string());
        host.clone()
            .handle(harness_start("ags_OPEN", "claude-code", None, false))
            .await;
        let handle = host
            .harness_handles
            .lock()
            .unwrap()
            .iter()
            .find(|(_, (s, _, _))| s == "ags_OPEN")
            .map(|(h, _)| h.clone())
            .unwrap();
        let id = "55555555-5555-4555-8555-555555555555";
        let socket = crate::mcp::socket_path(state.path());
        tokio::task::spawn_blocking(move || crate::harness::send(&socket, handle, id.into()))
            .await
            .unwrap()
            .unwrap();
        wait_for("the outsider's report", || {
            host.session("ags_OPEN")
                .and_then(|s| s.events.harness.lock().unwrap().clone())
                .as_deref()
                == Some(id)
        })
        .await;
        host.shutdown(Duration::from_millis(200)).await;
    }

    #[cfg(unix)]
    fn attention_posts(
        seen: &Mutex<Vec<(String, serde_json::Value)>>,
        session: &str,
    ) -> Vec<serde_json::Value> {
        seen.lock()
            .unwrap()
            .iter()
            .filter(|(p, _)| p.ends_with(&format!("/{session}/status")))
            .filter_map(|(_, b)| b.get("attention").cloned())
            .collect()
    }

    /// 134-9: no adapter's permission prompt is reported until its G-134-7
    /// passes. A session's own hook saying so changes nothing, and no
    /// status or `hello` carries the field.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(unix)]
    async fn no_adapter_reports_a_permission_prompt_yet() {
        assert!(crate::harness::PERMISSION_PROMPT_ADAPTERS.is_empty());
        let script = format!(
            "while [ ! -e go ]; do sleep 0.05; done; {}; {}; exec sleep 1000",
            probe("attend permission_prompt", false),
            probe("send 66666666-6666-4666-8666-666666666666", false),
        );
        let (host, seen, _state, roots) = harness_host(&script).await;
        host.clone()
            .handle(harness_start("ags_OFF", "claude-code", None, false))
            .await;
        std::fs::write(roots.path().join("w").join("go"), "").unwrap();
        wait_for("the id after the prompt", || {
            harness_posts(&seen, "ags_off")
                .contains(&"66666666-6666-4666-8666-666666666666".to_string())
        })
        .await;
        let s = host.session("ags_OFF").unwrap();
        assert!(!s.events.attention_hooks);
        assert_eq!(*s.events.attention.lock().unwrap(), None);
        assert_eq!(
            attention_posts(&seen, "ags_off"),
            Vec::<serde_json::Value>::new()
        );
        host.hello().await.unwrap();
        let hello = seen
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(p, _)| p.ends_with("/hello"))
            .map(|(_, b)| b.clone())
            .unwrap();
        assert!(hello["sessions"][0].get("attention").is_none(), "{hello}");
        let settings = std::fs::read_to_string(
            crate::mcp::session_dir(&host.state_dir, "ags_OFF").join("claude-settings.json"),
        )
        .unwrap();
        assert!(!settings.contains("attention"), "{settings}");
        host.shutdown(Duration::from_millis(200)).await;
    }

    /// 134-9 with an adapter on, as once its gate passes: the session's own
    /// hook sets and clears it, each change reaches the server once, a value
    /// that is neither is ignored, and so is a handle no session has.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(unix)]
    async fn a_permission_prompt_is_set_and_cleared_by_the_sessions_hook() {
        let marker = "77777777-7777-4777-8777-777777777777";
        let second = "88888888-8888-4888-8888-888888888888";
        let wait = |file: &str| format!("while [ ! -e {file} ]; do sleep 0.05; done");
        let script = format!(
            "{}; {}; {}; {}; {}; {}; {}; {}; {}; {}; {}; exec sleep 1000",
            wait("go"),
            probe("attend-as not-a-handle permission_prompt", false),
            probe("attend idle_prompt", false),
            probe(&format!("send {marker}"), false),
            wait("go2"),
            probe("attend permission_prompt", false),
            probe("attend permission_prompt", false),
            probe("attend idle_prompt", false),
            probe(&format!("send {second}"), false),
            wait("go3"),
            probe("attend none", false),
        );
        let (host, seen, state, roots) = harness_host(&script).await;
        host.gates.lock().unwrap().permission_prompt = &["claude-code"];
        host.clone()
            .handle(harness_start("ags_ON", "claude-code", None, false))
            .await;
        let s = host.session("ags_ON").unwrap();
        assert!(s.events.attention_hooks);
        let settings: serde_json::Value = serde_json::from_slice(
            &std::fs::read(
                crate::mcp::session_dir(&host.state_dir, "ags_ON").join("claude-settings.json"),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            settings["hooks"]["Notification"][0]["matcher"],
            "permission_prompt"
        );
        // The session's own handle from outside its tree (135): refused on
        // a host that checks who connects.
        let handle = host
            .harness_handles
            .lock()
            .unwrap()
            .iter()
            .find(|(_, (s, _, _))| s == "ags_ON")
            .map(|(h, _)| h.clone())
            .unwrap();
        let socket = crate::mcp::socket_path(state.path());
        tokio::task::spawn_blocking(move || {
            crate::harness::send_attention(&socket, handle, "permission_prompt".into())
        })
        .await
        .unwrap()
        .unwrap();
        if host.peer_identity.verified() {
            assert_eq!(*s.events.attention.lock().unwrap(), None, "an outsider");
        }
        let go = |file: &str| std::fs::write(roots.path().join("w").join(file), "").unwrap();
        go("go");
        wait_for("the marker", || {
            harness_posts(&seen, "ags_on").contains(&marker.to_string())
        })
        .await;
        assert_eq!(
            *s.events.attention.lock().unwrap(),
            None,
            "another handle and another value change nothing"
        );
        go("go2");
        wait_for("the prompt", || {
            attention_posts(&seen, "ags_on").contains(&json!("permission_prompt"))
        })
        .await;
        wait_for("the second marker", || {
            harness_posts(&seen, "ags_on").contains(&second.to_string())
        })
        .await;
        assert_eq!(
            *s.events.attention.lock().unwrap(),
            Some("permission_prompt"),
            "another value leaves it as it is"
        );
        host.hello().await.unwrap();
        let hello = seen
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(p, _)| p.ends_with("/hello"))
            .map(|(_, b)| b.clone())
            .unwrap();
        assert_eq!(hello["sessions"][0]["attention"], "permission_prompt");
        go("go3");
        wait_for("the answer", || {
            attention_posts(&seen, "ags_on").last() == Some(&serde_json::Value::Null)
        })
        .await;
        // Every post carries the whole state, so the second marker's post
        // repeats the prompt (decision 155's fast path posts the prompt
        // before the marker arrives); no post repeats the one before it.
        let mut changes = attention_posts(&seen, "ags_on");
        changes.dedup();
        assert_eq!(
            changes
                .into_iter()
                .skip_while(|a| a.is_null())
                .collect::<Vec<_>>(),
            [json!("permission_prompt"), serde_json::Value::Null],
            "one post per change"
        );
        let bodies: Vec<_> = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(p, b)| p.ends_with("/ags_on/status") && b.get("attention").is_some())
            .map(|(_, b)| b.clone())
            .collect();
        assert!(
            bodies.windows(2).all(|w| w[0] != w[1]),
            "a post with nothing new: {bodies:?}"
        );
        assert_eq!(*s.events.attention.lock().unwrap(), None);
        host.shutdown(Duration::from_millis(200)).await;
    }

    /// Decision 89: the id a fresh Claude Code session starts with is
    /// reported, then whatever its hook says, but only through its own
    /// handle and only as an id Claude Code could have made. The reports
    /// come from the session's own processes, as a real hook's do: on a
    /// Linux host they are checked (decision 135).
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(unix)]
    async fn the_agents_session_id_is_reported_as_it_changes() {
        let cleared = "0c2bf366-2db2-42da-9c3c-9498392b1f63";
        let script = format!(
            "while [ ! -e go ]; do sleep 0.05; done; {}; {}; {}; exec sleep 1000",
            probe(&format!("as not-a-handle {cleared}"), false),
            probe("send ses_notclaude", false),
            probe(&format!("send {cleared}"), false),
        );
        let (host, seen, _state, roots) = harness_host(&script).await;
        host.clone()
            .handle(harness_start("ags_HARN", "claude-code", None, false))
            .await;
        let first = host
            .session("ags_HARN")
            .unwrap()
            .events
            .harness
            .lock()
            .unwrap()
            .clone()
            .unwrap();
        assert!(crate::harness::valid_id("claude-code", &first));
        wait_for("the first id", || {
            harness_posts(&seen, "ags_harn").contains(&first)
        })
        .await;
        std::fs::write(roots.path().join("w").join("go"), "").unwrap();
        wait_for("the cleared id", || {
            harness_posts(&seen, "ags_harn").last().map(String::as_str) == Some(cleared)
        })
        .await;
        assert_eq!(
            harness_posts(&seen, "ags_harn"),
            [first, cleared.to_string()]
        );

        host.hello().await.unwrap();
        let hello = seen
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(p, _)| p.ends_with("/hello"))
            .map(|(_, b)| b.clone())
            .unwrap();
        assert_eq!(hello["sessions"][0]["harness_session"], cleared);
        assert_eq!(hello["resume"], json!(["claude-code", "opencode", "codex"]));
        host.shutdown(Duration::from_millis(200)).await;
    }

    /// Decision 130a: the hello says which providers can have Storm's MCP —
    /// for built-ins only, whatever command runs them — and only those with
    /// conversations are offered for Resume.
    #[test]
    fn the_hello_says_which_providers_can_have_mcp() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let state = tempfile::tempdir().unwrap();
        let roots = tempfile::tempdir().unwrap();
        let key = HostKey::generate();
        key.save(state.path()).unwrap();
        HostConfig {
            server_url: "https://127.0.0.1:1".into(),
            server_id: "srv_TEST".into(),
            server_pubkey: HostKey::generate().public_key_b64(),
            host_id: "hst_TEST".into(),
            key_id: key.key_id.clone(),
        }
        .save(state.path())
        .unwrap();
        let mut toml = format!(
            "workspace_roots = [{:?}]\n",
            roots.path().display().to_string()
        );
        for id in [
            "claude-code",
            "opencode",
            "cursor",
            "command-code",
            "shell",
            "my-agent",
        ] {
            toml.push_str(&format!(
                "[[providers]]\nid = {id:?}\ncommand = \"/bin/true\"\n"
            ));
        }
        let host = Host::new(state.path(), toml::from_str(&toml).unwrap()).unwrap();
        let caps = host.capabilities();
        let mcp: Vec<(String, serde_json::Value)> = caps["providers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| (p["id"].as_str().unwrap().to_string(), p["mcp"].clone()))
            .collect();
        assert_eq!(
            mcp,
            [
                ("claude-code".to_string(), json!(true)),
                ("opencode".to_string(), json!(true)),
                ("cursor".to_string(), json!(false)),
                ("command-code".to_string(), json!(false)),
                ("shell".to_string(), json!(false)),
                ("my-agent".to_string(), serde_json::Value::Null),
            ]
        );
        assert_eq!(caps["resume"], json!(["claude-code", "opencode"]));

        // Decision 133-3: an installable agent says where its binary came
        // from and whether this host could install it; `shell` and an
        // unknown id say neither.
        let by_id = |id: &str| {
            caps["providers"]
                .as_array()
                .unwrap()
                .iter()
                .find(|p| p["id"] == id)
                .unwrap()
                .clone()
        };
        let claude = by_id("claude-code");
        // `/bin/true` exists on Linux only; elsewhere the agent is simply
        // not installed, and says nothing of where it came from.
        if claude["available"] == json!(true) {
            assert_eq!(claude["source"], "system", "{claude}");
        } else {
            assert!(claude.get("source").is_none(), "{claude}");
        }
        assert_eq!(claude["installable"], json!(cfg!(unix)), "{claude}");
        for id in ["shell", "my-agent"] {
            let p = by_id(id);
            assert!(
                p.get("installable").is_none() && p.get("source").is_none(),
                "{p}"
            );
        }
        let off = Host::new(
            state.path(),
            toml::from_str(&format!("agent_install = \"off\"\n{toml}")).unwrap(),
        )
        .unwrap();
        let claude = off.capabilities()["providers"][0].clone();
        assert_eq!(claude["install_blocked"], "disabled", "{claude}");
    }

    /// 131g: the inventory lists the account's plugins in the background
    /// with the provider's own program, and reports their remote servers
    /// once each, beside what launches found.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_inventory_reports_plugins_remote_servers() {
        use std::os::unix::fs::PermissionsExt;
        let state = tempfile::tempdir().unwrap();
        let key = HostKey::generate();
        key.save(state.path()).unwrap();
        HostConfig {
            server_url: "https://127.0.0.1:1".into(),
            server_id: "srv_TEST".into(),
            server_pubkey: HostKey::generate().public_key_b64(),
            host_id: "hst_TEST".into(),
            key_id: key.key_id.clone(),
        }
        .save(state.path())
        .unwrap();
        let bin = state.path().join("fake-claude");
        std::fs::write(
            &bin,
            r#"#!/bin/sh
[ "$1 $2 $3" = "plugin list --json" ] || exit 1
echo '[{"id":"slack@m","enabled":true,"installPath":"/nowhere","version":"1.0.0","mcpServers":{"slack":{"type":"http","url":"https://mcp.slack.com/mcp","oauth":{"clientId":"SECRET-ID"}}}},{"id":"proj@m","enabled":false,"projectEnabled":true,"installPath":"/nowhere","mcpServers":{"p":{"url":"https://p.example.com/mcp"}}}]'
"#,
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let toml = format!(
            "[[providers]]\nid = \"claude-code\"\ncommand = {:?}\n",
            bin.display().to_string()
        );
        let host = Host::new(state.path(), toml::from_str(&toml).unwrap()).unwrap();
        assert_eq!(host.capabilities()["plugin_mcp_remote"], json!([]));
        host.refresh_plugin_inventory();
        let mut remote = json!([]);
        for _ in 0..200 {
            remote = host.capabilities()["plugin_mcp_remote"].clone();
            if remote.as_array().is_some_and(|r| !r.is_empty()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let list = remote.as_array().unwrap();
        assert_eq!(list.len(), 1, "only the account's own plugins: {remote}");
        assert_eq!(list[0]["plugin"], "slack");
        assert_eq!(list[0]["plugin_version"], "1.0.0");
        assert_eq!(list[0]["auth_hint"], "vendor_client");
        assert!(!remote.to_string().contains("SECRET-ID"));
        host.launch_remote.lock().unwrap().extend([list[0].clone(), json!({"agent": "claude-code", "plugin": "proj", "server": "p", "url": "https://p.example.com/mcp"})]);
        assert_eq!(
            host.capabilities()["plugin_mcp_remote"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
    }

    /// A resume names the conversation and skips the opening prompt; an id
    /// the provider could not have made never reaches a command line.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(unix)]
    async fn a_resume_reopens_the_conversation_or_fails_to_start() {
        let (host, seen, _state, _roots) =
            harness_host(r#"echo "ARGS $0 $*"; exec sleep 1000"#).await;
        let ses = "ses_ed5303b0dffeRnwXZdkDih2uxK";
        host.clone()
            .handle(harness_start("ags_RES", "opencode", Some(ses), true))
            .await;
        wait_for("the resumed id", || {
            harness_posts(&seen, "ags_res").contains(&ses.to_string())
        })
        .await;
        let output = || -> String {
            seen.lock()
                .unwrap()
                .iter()
                .filter(|(p, _)| p.ends_with("/ags_res/terminal/output"))
                .map(|(_, b)| {
                    String::from_utf8_lossy(
                        &BASE64
                            .decode(b["data"].as_str().unwrap().as_bytes())
                            .unwrap(),
                    )
                    .into_owned()
                })
                .collect()
        };
        wait_for("the arguments", || output().contains("ARGS")).await;
        let out = output();
        assert!(out.contains(&format!("-s {ses}")), "{out}");
        assert!(!out.contains("--prompt"), "{out}");

        host.clone()
            .handle(harness_start(
                "ags_BAD",
                "claude-code",
                Some("--dangerously-skip-permissions"),
                false,
            ))
            .await;
        assert!(host.session("ags_BAD").is_none());
        assert!(
            seen.lock()
                .unwrap()
                .iter()
                .any(|(p, b)| p.ends_with("/ags_bad/status") && b["end_reason"] == "start_failure")
        );
        host.shutdown(Duration::from_millis(200)).await;
    }

    #[cfg(unix)]
    fn child_command(
        request: &str,
        op: ChildOp,
        child: Option<&str>,
        target: Option<&str>,
    ) -> Command {
        Command::ChildWorkspace {
            request: request.into(),
            op,
            child: child.map(Into::into),
            parent: Some("ags_P".into()),
            target: target.map(Into::into),
        }
    }

    #[cfg(unix)]
    fn child_answer(
        seen: &Arc<Mutex<Vec<(String, serde_json::Value)>>>,
        request: &str,
    ) -> Option<serde_json::Value> {
        seen.lock()
            .unwrap()
            .iter()
            .find(|(p, _)| p.ends_with(&format!("/v1/runtime/children/{request}")))
            .map(|(_, b)| b.clone())
    }

    /// Decision 137-3: a host carries `child.workspace` to its helper and
    /// posts the helper's answer, or its refusal's code, back; it decides
    /// nothing itself. Only an isolated host says it can.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(target_os = "linux")]
    async fn a_child_workspace_command_is_carried_to_the_helper_and_answered() {
        let (host, seen, helper, _state, _roots) = isolated_host_for("shell", &[]).await;
        assert_eq!(host.capabilities()["child_workspaces"], json!(true));
        host.clone()
            .handle(child_command("cwr_1", ChildOp::List, None, None))
            .await;
        let v = child_answer(&seen, "cwr_1").unwrap();
        assert_eq!(v["answer"]["orphans"], json!(["ags_LOST"]));
        assert!(v["answer"].get("ok").is_none() && v["answer"].get("op").is_none());
        host.clone()
            .handle(child_command("cwr_2", ChildOp::Export, Some("ags_C"), None))
            .await;
        let v = child_answer(&seen, "cwr_2").unwrap();
        assert_eq!(
            v["answer"]["patch"].as_str().unwrap().len(),
            200 << 10,
            "a whole diff"
        );
        host.clone()
            .handle(child_command(
                "cwr_3",
                ChildOp::Import,
                Some("ags_C"),
                Some("storm/ags_C"),
            ))
            .await;
        assert_eq!(
            child_answer(&seen, "cwr_3").unwrap()["answer"]["branch"],
            "storm/ags_C"
        );
        host.clone()
            .handle(child_command("cwr_4", ChildOp::Export, Some("ags_X"), None))
            .await;
        assert_eq!(
            child_answer(&seen, "cwr_4").unwrap(),
            json!({"refused": "no_child"})
        );
        host.clone()
            .handle(child_command(
                "cwr_5",
                ChildOp::Dispose,
                Some("ags_C"),
                None,
            ))
            .await;
        assert_eq!(
            child_answer(&seen, "cwr_5").unwrap()["answer"]["removed"],
            true
        );
        let ops = helper.seen.lock().unwrap().ops.clone();
        for want in [
            "child_list ",
            "child_export ags_C",
            "child_import ags_C",
            "child_dispose ags_C",
        ] {
            assert!(ops.iter().any(|o| o == want), "{want} in {ops:?}");
        }
        host.clone()
            .handle(child_command("../evil", ChildOp::List, None, None))
            .await;
        assert!(!seen.lock().unwrap().iter().any(|(p, _)| p.contains("evil")));
        host.shutdown(Duration::from_millis(200)).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    #[cfg(unix)]
    async fn a_host_without_isolation_has_no_child_workspaces() {
        let (host, seen, _state, _roots) = harness_host("exec sleep 1000").await;
        assert!(host.capabilities().get("child_workspaces").is_none());
        host.clone()
            .handle(child_command("cwr_1", ChildOp::List, None, None))
            .await;
        assert_eq!(
            child_answer(&seen, "cwr_1").unwrap(),
            json!({"refused": "isolation_off"})
        );
        host.shutdown(Duration::from_millis(200)).await;
    }

    /// 151 N6: a host with isolation off still has no child workspaces, but
    /// starts a child itself, as a plain session of its account, in its
    /// parent's workspace, or in a `cwd` that is canonical and inside a
    /// root; anything else fails its start, and a `cwd` gone is `cwd_gone`.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(unix)]
    async fn a_host_without_isolation_starts_a_child_in_its_parents_workspace() {
        let out = tempfile::tempdir().unwrap();
        let script = format!("pwd > {}/pwd.$$; exec sleep 1000", out.path().display());
        let (host, seen, _state, roots) = harness_host(&script).await;
        assert!(host.capabilities().get("child_workspaces").is_none());
        let w = roots.path().join("w").canonicalize().unwrap();
        std::fs::create_dir(w.join("sub")).unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), w.join("link")).unwrap();
        let status = |id: &str| -> Option<serde_json::Value> {
            let path = format!("/sessions/{}/status", id.to_lowercase());
            seen.lock()
                .unwrap()
                .iter()
                .rev()
                .find(|(p, _)| p.ends_with(&path))
                .map(|(_, b)| b.clone())
        };
        let pwds = || -> Vec<String> {
            let mut all: Vec<String> = std::fs::read_dir(out.path())
                .unwrap()
                .flatten()
                .map(|e| {
                    std::fs::read_to_string(e.path())
                        .unwrap()
                        .trim()
                        .to_string()
                })
                .collect();
            all.sort();
            all
        };
        let start = |id: &str, cwd: Option<String>| {
            let mut start = spawned_start();
            if let Command::Start {
                session, cwd: to, ..
            } = &mut start
            {
                *session = id.into();
                *to = cwd;
            }
            start
        };

        host.clone().handle(start("ags_N6PLAIN", None)).await;
        wait_for("the child's directory", || pwds().len() == 1).await;
        assert_eq!(pwds(), [w.display().to_string()]);
        wait_for("its running report", || {
            status("ags_N6PLAIN").is_some_and(|b| b["status"] == "running")
        })
        .await;
        assert!(
            status("ags_N6PLAIN")
                .unwrap()
                .get("child_workspace")
                .is_none(),
            "no workspace of its own"
        );

        let sub = w.join("sub").display().to_string();
        host.clone()
            .handle(start("ags_N6CWD", Some(sub.clone())))
            .await;
        wait_for("the second child's directory", || pwds().len() == 2).await;
        assert!(pwds().contains(&sub), "{:?}", pwds());

        for (id, cwd, why) in [
            (
                "ags_N6OUT",
                elsewhere.path().display().to_string(),
                "start_failure",
            ),
            (
                "ags_N6LINK",
                w.join("link").display().to_string(),
                "start_failure",
            ),
            (
                "ags_N6DOTS",
                format!("{}/sub/../sub", w.display()),
                "start_failure",
            ),
            ("ags_N6REL", "w/sub".to_string(), "start_failure"),
            (
                "ags_N6GONE",
                w.join("gone").display().to_string(),
                "cwd_gone",
            ),
        ] {
            host.clone().handle(start(id, Some(cwd.clone()))).await;
            assert_eq!(
                status(id),
                Some(json!({"status": "failed", "end_reason": why})),
                "{cwd}"
            );
        }
        assert_eq!(pwds().len(), 2, "nothing else started");
        host.shutdown(Duration::from_millis(200)).await;
    }

    /// Decision 141c: `workspace.create` as the server sends it makes the
    /// folder, names it in an inventory posted before the answer, and a
    /// refusal is its code; a malformed request id is never answered.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(unix)]
    async fn a_new_workspace_is_made_reported_and_answered() {
        let (host, seen, _state, roots) = harness_host("exec sleep 1000").await;
        assert_eq!(host.capabilities()["workspace_create"], json!(true));
        let command = |request: &str, name: &str| {
            serde_json::from_value::<Envelope>(json!({"cmd_seq": 7, "type": "workspace.create",
                "request": request, "name": name, "git": false}))
            .unwrap()
            .command
        };
        let posts = |path: &str| -> Vec<(usize, serde_json::Value)> {
            seen.lock()
                .unwrap()
                .iter()
                .enumerate()
                .filter(|(_, (p, _))| p.ends_with(path))
                .map(|(i, (_, b))| (i, b.clone()))
                .collect()
        };
        host.clone().handle(command("wsr_1", "demo")).await;
        assert!(roots.path().join("demo").is_dir());
        let answer = posts("/v1/runtime/workspaces/wsr_1");
        assert_eq!(answer.len(), 1);
        assert_eq!(answer[0].1, json!({"answer": {"name": "demo"}}));
        let inventory = posts("/v1/runtime/inventory");
        let (at, caps) = inventory.last().unwrap();
        assert!(*at < answer[0].0, "the inventory goes first");
        assert!(
            caps["workspaces"]
                .as_array()
                .unwrap()
                .contains(&json!("demo"))
        );

        for (request, name, code) in [("wsr_2", "demo", "exists"), ("wsr_3", "../x", "bad_name")] {
            host.clone().handle(command(request, name)).await;
            assert_eq!(
                posts(&format!("/v1/runtime/workspaces/{request}"))[0].1,
                json!({"refused": code})
            );
        }
        host.clone().handle(command("../evil", "x")).await;
        assert!(!seen.lock().unwrap().iter().any(|(p, _)| p.contains("evil")));
        assert!(!roots.path().join("x").exists());
        host.shutdown(Duration::from_millis(200)).await;
    }

    /// Decision 162-2: `diag` answers with this host's own ring, never the
    /// CLI's disk-tail path, and a malformed request id is never answered.
    #[tokio::test]
    async fn diag_answers_with_the_live_ring() {
        let (host, seen, _state, _roots) = test_host(vec![]).await;
        assert_eq!(host.capabilities()["diag"], json!(true));
        host.ring.push("line one");
        host.ring
            .push("Authorization: Bearer stk_SUPERSECRETVALUE0123456789");

        host.clone()
            .handle(Command::Diag {
                request_id: "dgr_1".into(),
            })
            .await;

        let posts: Vec<serde_json::Value> = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(p, _)| p.ends_with("/v1/runtime/diag"))
            .map(|(_, b)| b.clone())
            .collect();
        assert_eq!(posts.len(), 1);
        assert_eq!(posts[0]["request_id"], "dgr_1");
        let diag = &posts[0]["diag"];
        assert_eq!(diag["component"], "storm-runtime");
        assert_eq!(diag["runtime"]["online"], true);
        assert_eq!(diag["runtime"]["enrolled"], true);
        let logs = diag["logs"].as_array().unwrap();
        assert!(logs.contains(&json!("line one")));
        for log in logs {
            assert!(!log.as_str().unwrap().contains("SUPERSECRETVALUE0123456789"));
        }

        host.clone()
            .handle(Command::Diag {
                request_id: "../evil".into(),
            })
            .await;
        assert_eq!(
            seen.lock()
                .unwrap()
                .iter()
                .filter(|(p, _)| p.ends_with("/v1/runtime/diag"))
                .count(),
            1,
            "a malformed request id is never answered"
        );
    }

    /// A host whose agents are the given scripts, linked to a recording
    /// server.
    #[cfg(unix)]
    async fn sign_in_host(
        settings: &str,
        scripts: &[(&str, &str)],
    ) -> (
        Arc<Host>,
        Arc<Mutex<Vec<(String, serde_json::Value)>>>,
        tempfile::TempDir,
        tempfile::TempDir,
    ) {
        use std::os::unix::fs::PermissionsExt;
        let _ = rustls::crypto::ring::default_provider().install_default();
        let (url, seen) = recording_server().await;
        let state = tempfile::tempdir().unwrap();
        let roots = tempfile::tempdir().unwrap();
        let key = HostKey::generate();
        key.save(state.path()).unwrap();
        HostConfig {
            server_url: url,
            server_id: "srv_TEST".into(),
            server_pubkey: HostKey::generate().public_key_b64(),
            host_id: "hst_TEST".into(),
            key_id: key.key_id.clone(),
        }
        .save(state.path())
        .unwrap();
        let mut toml = format!(
            "{settings}\ncodex_home = \"storm\"\nworkspace_roots = [{:?}]\n",
            roots.path().display().to_string()
        );
        for (id, body) in scripts {
            let bin = roots.path().join(format!("{id}.sh"));
            std::fs::write(&bin, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
            toml.push_str(&format!(
                "[[providers]]\nid = {id:?}\ncommand = {:?}\n",
                bin.display().to_string()
            ));
        }
        let host = Host::new(state.path(), toml::from_str(&toml).unwrap()).unwrap();
        *host.token.write().await = Some("sht_test".into());
        host.link_up.send_replace(true);
        (host, seen, state, roots)
    }

    /// 153-S4: each agent's own status command decides, in its sessions'
    /// environment; the inventory says only the state, never what it
    /// printed, and a refresh soon after does not run it again.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(unix)]
    async fn the_inventory_says_whether_each_agent_is_signed_in_and_nothing_it_printed() {
        let (host, seen, _state, roots) = sign_in_host(
            "",
            &[
                (
                    "claude-code",
                    "[ \"$*\" = \"auth status\" ] || exit 9; echo ran >> \"$(dirname \"$0\")/claude-runs\"; echo LEAK-claude-sk-ant; exit 0",
                ),
                (
                    "codex",
                    "case \"$CODEX_HOME\" in */agents/codex) ;; *) exit 7;; esac; echo LEAK-codex; exit 1",
                ),
                ("cursor", "echo 'LEAK-cursor Not logged in'"),
                ("command-code", "echo LEAK-cc; exit 0"),
            ],
        )
        .await;
        let keyed = std::env::var_os("OPENAI_API_KEY").is_some()
            || std::env::var_os("CODEX_API_KEY").is_some();
        host.probe_sign_in(false);
        wait_for("an inventory with sign-in", || {
            seen.lock().unwrap().iter().any(|(p, b)| {
                p.ends_with("/inventory") && b["providers"][0].get("signed_in").is_some()
            })
        })
        .await;
        let caps = host.capabilities();
        let by_id = |id: &str| {
            caps["providers"]
                .as_array()
                .unwrap()
                .iter()
                .find(|p| p["id"] == id)
                .unwrap()
                .clone()
        };
        assert_eq!(by_id("claude-code")["signed_in"], json!(true));
        if !keyed {
            assert_eq!(
                by_id("codex")["signed_in"],
                json!(false),
                "Storm's own home"
            );
        }
        for id in ["cursor", "command-code"] {
            assert!(by_id(id).get("signed_in").is_none(), "{id}: unknown");
        }
        let posted = serde_json::to_string(&*seen.lock().unwrap()).unwrap();
        assert!(!posted.contains("LEAK"), "{posted}");

        host.probe_sign_in(false);
        host.clone().handle(Command::Refresh).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        let runs = std::fs::read_to_string(roots.path().join("claude-runs")).unwrap();
        assert_eq!(runs.lines().count(), 1, "not again within SIGN_IN_MIN");
    }

    /// 153-S4: on a per-session host the account's sign-in is not the
    /// sessions', so nothing runs and every agent is unknown.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(unix)]
    async fn a_per_session_host_runs_no_sign_in_probe() {
        let (host, _seen, _state, roots) = sign_in_host(
            "isolation = \"per-session\"",
            &[("claude-code", "touch \"$(dirname \"$0\")/ran\"; exit 0")],
        )
        .await;
        host.probe_sign_in(true);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!roots.path().join("ran").exists());
        assert!(
            host.capabilities()["providers"][0]
                .get("signed_in")
                .is_none()
        );
    }

    /// Decision 133-4: a job the host must refuse is reported failed with
    /// its stable code, and never touches the managed folder.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(unix)]
    async fn an_agent_job_is_refused_with_a_stable_code() {
        let failed = |seen: &Arc<Mutex<Vec<(String, serde_json::Value)>>>, job: &str| {
            seen.lock()
                .unwrap()
                .iter()
                .find(|(p, b)| {
                    p.ends_with(&format!("/agents/jobs/{job}")) && b.get("failed").is_some()
                })
                .map(|(_, b)| b["failed"].as_str().unwrap().to_string())
        };
        let install = |job: &str, agent: &str, op: crate::install::Op| Command::AgentInstall {
            job: job.into(),
            agent: agent.into(),
            op,
        };
        let (host, seen, state, _roots) =
            harness_host(r#"echo "ARGS $0 $*"; exec sleep 1000"#).await;
        assert_eq!(host.capabilities()["agent_install"], json!(true));

        host.clone()
            .handle(install("agj_a1", "shell", crate::install::Op::Install))
            .await;
        assert_eq!(failed(&seen, "agj_a1").as_deref(), Some("unknown_agent"));

        host.clone()
            .handle(install("agj_a2", "codex", crate::install::Op::Remove))
            .await;
        assert_eq!(
            failed(&seen, "agj_a2").as_deref(),
            Some("not_managed"),
            "nothing of Storm's to remove"
        );

        host.clone()
            .handle(harness_start("ags_LIVE", "opencode", None, false))
            .await;
        host.clone()
            .handle(install("agj_a3", "opencode", crate::install::Op::Remove))
            .await;
        assert_eq!(failed(&seen, "agj_a3").as_deref(), Some("in_use"));

        host.clone()
            .handle(install("../evil", "codex", crate::install::Op::Install))
            .await;
        assert!(
            !seen.lock().unwrap().iter().any(|(p, _)| p.contains("evil")),
            "a malformed job id is never put in a URL"
        );
        assert!(
            !crate::agents::managed_dir(state.path())
                .join("opencode")
                .exists()
        );

        let (off, seen, _state, _roots) =
            harness_host_with(r#"exec sleep 1000"#, "agent_install = \"off\"").await;
        off.clone()
            .handle(install(
                "agj_b1",
                "claude-code",
                crate::install::Op::Install,
            ))
            .await;
        assert_eq!(failed(&seen, "agj_b1").as_deref(), Some("disabled"));
    }

    /// Decision 132: a Claude Code session keeps the agent's own MCP servers
    /// (no `--strict-mcp-config`) unless the host says `storm-only`, which
    /// holds even for a session without Storm's servers.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(unix)]
    async fn claude_code_keeps_its_own_servers_unless_the_host_is_storm_only() {
        let script = r#"echo "ARGS $0 $*"; exec sleep 1000"#;
        let args_of = |seen: &Arc<Mutex<Vec<(String, serde_json::Value)>>>, session: &str| {
            seen.lock()
                .unwrap()
                .iter()
                .filter(|(p, _)| p.ends_with(&format!("/{session}/terminal/output")))
                .map(|(_, b)| {
                    String::from_utf8_lossy(
                        &BASE64
                            .decode(b["data"].as_str().unwrap().as_bytes())
                            .unwrap(),
                    )
                    .into_owned()
                })
                .collect::<String>()
        };
        let grant = vec![crate::mcp::McpGrant {
            id: "storm".into(),
            slug: "storm".into(),
            plugin_origin: None,
        }];

        let (host, seen, _state, _roots) = harness_host(script).await;
        let mut start = harness_start("ags_OWN", "claude-code", None, false);
        if let Command::Start { mcp, .. } = &mut start {
            *mcp = grant.clone();
        }
        host.clone().handle(start).await;
        wait_for("the arguments", || {
            args_of(&seen, "ags_own").contains("ARGS")
        })
        .await;
        let out = args_of(&seen, "ags_own");
        assert!(out.contains("--mcp-config"), "{out}");
        assert!(!out.contains("--strict-mcp-config"), "{out}");

        let (host, seen, _state, _roots) =
            harness_host_with(script, "agent_mcp = \"storm-only\"").await;
        host.clone()
            .handle(harness_start("ags_ONLY", "claude-code", None, false))
            .await;
        wait_for("the arguments", || {
            args_of(&seen, "ags_only").contains("ARGS")
        })
        .await;
        let out = args_of(&seen, "ags_only");
        assert!(
            out.contains("--strict-mcp-config"),
            "no grants, still strict: {out}"
        );
    }

    /// Decision 130b: a Codex session runs in Storm's own home, with its
    /// servers in its own profile that asks for each tool, the prompt last,
    /// and the profile gone when the session ends; a resume names the
    /// conversation and has no prompt.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(unix)]
    async fn a_codex_session_gets_its_own_profile_in_storms_home() {
        let (host, seen, state, _roots) =
            harness_host(r#"echo "ARGS $0 $*"; echo "HOME=$CODEX_HOME"; exec sleep 1000"#).await;
        let output = |session: &str| -> String {
            seen.lock()
                .unwrap()
                .iter()
                .filter(|(p, _)| p.ends_with(&format!("/{session}/terminal/output")))
                .map(|(_, b)| {
                    String::from_utf8_lossy(
                        &BASE64
                            .decode(b["data"].as_str().unwrap().as_bytes())
                            .unwrap(),
                    )
                    .into_owned()
                })
                .collect()
        };
        let home = crate::codex::home(state.path());
        let mut start = harness_start("ags_CDX", "codex", None, true);
        if let Command::Start { mcp, .. } = &mut start {
            *mcp = vec![
                crate::mcp::McpGrant {
                    id: "mcc_storm".into(),
                    slug: "storm".into(),
                    plugin_origin: None,
                },
                crate::mcp::McpGrant {
                    id: "mcc_bad".into(),
                    slug: "Bad Slug".into(),
                    plugin_origin: None,
                },
            ];
        }
        host.clone().handle(start).await;
        wait_for("the arguments", || output("ags_cdx").contains("HOME=")).await;
        let out = output("ags_cdx");
        assert!(out.contains("-p storm-ags_CDX"), "{out}");
        assert!(
            out.contains(&format!("-p storm-ags_CDX {}", crate::mcp::OPENING_PROMPT)),
            "the prompt comes last: {out}"
        );
        assert!(out.contains(&format!("HOME={}", home.display())), "{out}");
        let profile: toml::Table = std::fs::read_to_string(home.join("storm-ags_CDX.config.toml"))
            .unwrap()
            .parse()
            .unwrap();
        let servers = profile["mcp_servers"].as_table().unwrap();
        assert_eq!(
            servers.keys().collect::<Vec<_>>(),
            ["storm"],
            "a bad slug is dropped"
        );
        assert_eq!(
            servers["storm"]
                .get("default_tools_approval_mode")
                .and_then(toml::Value::as_str),
            crate::platform::is_service_context().then_some("prompt"),
            "G2 is the service's"
        );
        let config: toml::Table = std::fs::read_to_string(home.join("config.toml"))
            .unwrap()
            .parse()
            .unwrap();
        // Decision 132c: the workspace's trust is Codex's own question, and
        // Storm's hook carries its trust record.
        assert!(config.get("projects").is_none(), "{config}");
        assert!(!config["hooks"]["state"].as_table().unwrap().is_empty());

        host.clone()
            .handle(Command::End {
                session: "ags_CDX".into(),
            })
            .await;
        wait_for("the profile to go", || {
            !home.join("storm-ags_CDX.config.toml").exists()
        })
        .await;

        let id = "01a15d7b-580b-7e12-87d8-0ba9ab803093";
        host.clone()
            .handle(harness_start("ags_CDR", "codex", Some(id), true))
            .await;
        wait_for("the resume", || output("ags_cdr").contains("HOME=")).await;
        let out = output("ags_cdr");
        assert!(out.contains(&format!("resume {id}")), "{out}");
        assert!(!out.contains(crate::mcp::OPENING_PROMPT), "{out}");
        wait_for("the resumed id", || {
            harness_posts(&seen, "ags_cdr").contains(&id.to_string())
        })
        .await;
        host.shutdown(Duration::from_millis(200)).await;
    }

    /// D15 AM43: the host reads the agent's title from its output and posts
    /// the name and activity, once per change, and `hello` carries them.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(unix)]
    async fn the_agents_title_is_reported_once_per_change() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let (url, seen) = recording_server().await;
        let state = tempfile::tempdir().unwrap();
        let roots = tempfile::tempdir().unwrap();
        std::fs::create_dir(roots.path().join("w")).unwrap();
        let key = HostKey::generate();
        key.save(state.path()).unwrap();
        HostConfig {
            server_url: url,
            server_id: "srv_TEST".into(),
            server_pubkey: HostKey::generate().public_key_b64(),
            host_id: "hst_TEST".into(),
            key_id: key.key_id.clone(),
        }
        .save(state.path())
        .unwrap();
        let script = r#"t() { printf '\033]0;%s\007' "$1"; }
            t '✳ Claude Code'; t '◐ Fix the login'; t '◑ Fix the login'
            t '◐ Fix the login'; sleep 1.5; t '✳ Claude Code'; exec sleep 1000"#;
        let config: RuntimeConfig = toml::from_str(&format!(
            "workspace_roots = [{:?}]\n[[providers]]\nid = \"shell\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", {:?}]\n",
            roots.path().display().to_string(),
            script,
        ))
        .unwrap();
        let host = Host::new(state.path(), config).unwrap();
        *host.token.write().await = Some("sht_test".into());
        host.link_up.send_replace(true);
        host.clone()
            .handle(Command::Start {
                session: "ags_TITLE".into(),
                workspace: "w".into(),
                provider: "shell".into(),
                interaction: Some("terminal".into()),
                terminal: Size { cols: 80, rows: 24 },
                mcp: Vec::new(),
                context: false,
                resume: None,
                provider_credential: None,
                credentials: None,
                model: None,
                permission_mode: None,
                spawn: false,
                resumed_from: None,
                child_of: None,
                cwd: None,
                typed_input: None,
                terminal_brightness: None,
            })
            .await;

        let titled = || -> Vec<serde_json::Value> {
            seen.lock()
                .unwrap()
                .iter()
                .filter(|(p, b)| p.ends_with("/ags_title/status") && b.get("title").is_some())
                .map(|(_, b)| json!({"title": b["title"], "activity": b["activity"]}))
                .collect()
        };
        let want = [
            json!({"title": null, "activity": "idle"}),
            json!({"title": "Fix the login", "activity": "working"}),
            json!({"title": "Fix the login", "activity": "idle"}),
        ];
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while titled().last() != want.last() {
            assert!(std::time::Instant::now() < deadline, "got {:?}", titled());
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let got = titled();
        assert!(
            got.len() <= want.len(),
            "a spinner frame was reported: {got:?}"
        );
        assert!(got.contains(&want[1]), "{got:?}");

        host.hello().await.unwrap();
        let hello = seen
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(p, _)| p.ends_with("/hello"))
            .map(|(_, b)| b.clone())
            .unwrap();
        let entry = &hello["sessions"][0];
        assert_eq!(entry["title"], "Fix the login");
        assert_eq!(entry["activity"], "idle");
        host.shutdown(Duration::from_millis(200)).await;
    }

    /// 154-R1: under output that never lets the ring drain, a title change
    /// is still posted within 1.2 s, at most once a second, and the output
    /// still goes up in order.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(unix)]
    async fn a_title_change_is_posted_under_continuous_output() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        SLOW_OUTPUT.lock().unwrap().push("ags_busy".into());
        let (url, seen) = recording_server().await;
        let state = tempfile::tempdir().unwrap();
        let roots = tempfile::tempdir().unwrap();
        std::fs::create_dir(roots.path().join("w")).unwrap();
        let key = HostKey::generate();
        key.save(state.path()).unwrap();
        HostConfig {
            server_url: url,
            server_id: "srv_TEST".into(),
            server_pubkey: HostKey::generate().public_key_b64(),
            host_id: "hst_TEST".into(),
            key_id: key.key_id.clone(),
        }
        .save(state.path())
        .unwrap();
        let script = r#"t() { printf '\033]0;%s\007' "$1"; }
            t '✳ Claude Code'; (while :; do echo tick; sleep 0.01; done) &
            sleep 1.5; t '◐ Fix the login'; sleep 0.2; t '✳ Fix the login'; exec sleep 1000"#;
        let config: RuntimeConfig = toml::from_str(&format!(
            "workspace_roots = [{:?}]\n[[providers]]\nid = \"shell\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", {:?}]\n",
            roots.path().display().to_string(),
            script,
        ))
        .unwrap();
        let host = Host::new(state.path(), config).unwrap();
        *host.token.write().await = Some("sht_test".into());
        host.link_up.send_replace(true);
        host.clone()
            .handle(Command::Start {
                session: "ags_BUSY".into(),
                workspace: "w".into(),
                provider: "shell".into(),
                interaction: Some("terminal".into()),
                terminal: Size { cols: 80, rows: 24 },
                mcp: Vec::new(),
                context: false,
                resume: None,
                provider_credential: None,
                credentials: None,
                model: None,
                permission_mode: None,
                spawn: false,
                resumed_from: None,
                child_of: None,
                cwd: None,
                typed_input: None,
                terminal_brightness: None,
            })
            .await;
        let s = host.session("ags_BUSY").expect("the session started");

        async fn when(what: &str, mut ok: impl FnMut() -> bool) -> std::time::Instant {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while !ok() {
                assert!(std::time::Instant::now() < deadline, "never saw {what}");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            std::time::Instant::now()
        }
        use crate::terminal::Activity;
        let shown = |activity: Activity| {
            let title = s.events.title.lock().unwrap().current().clone();
            title.name.as_deref() == Some("Fix the login") && title.activity == Some(activity)
        };
        let posted = |activity: &str| {
            seen.lock().unwrap().iter().any(|(p, b)| {
                p.ends_with("/ags_busy/status")
                    && b["title"] == "Fix the login"
                    && b["activity"] == activity
            })
        };

        let working_seen = when("the working title", || shown(Activity::Working)).await;
        let working_posted = when("working posted", || posted("working")).await;
        assert!(
            working_posted - working_seen <= Duration::from_millis(1200),
            "took {:?}",
            working_posted - working_seen
        );
        let behind = || {
            let sent = *s.sent.lock().unwrap();
            matches!(
                s.events.ring.lock().unwrap().read(sent, 1),
                Read::Data { .. }
            )
        };
        assert!(behind(), "the output was meant to be still flowing");
        let idle_posted = when("idle posted", || posted("idle")).await;
        assert!(
            idle_posted - working_posted >= Duration::from_millis(900),
            "two title posts {:?} apart",
            idle_posted - working_posted
        );
        assert!(
            idle_posted - working_posted <= Duration::from_millis(1200),
            "the second change took {:?}",
            idle_posted - working_posted
        );

        let mut next = 0;
        for (_, b) in seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(p, _)| p.ends_with("/ags_busy/terminal/output"))
        {
            assert_eq!(b["offset"], next, "the output is in order and whole");
            next += BASE64
                .decode(b["data"].as_str().unwrap().as_bytes())
                .unwrap()
                .len() as u64;
        }
        assert!(next > 0);
        host.shutdown(Duration::from_millis(200)).await;
    }

    /// AM37: a shutdown ends a session and everything it spawned — here a
    /// child that ignores SIGHUP, which only the group SIGKILL after the grace
    /// can end — posts no ending, and leaves `sessions.json` listing it, so
    /// the next `hello` reports `failed (host_restart)` (§13).
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(unix)]
    async fn a_shutdown_ends_every_session_and_posts_no_ending() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let (url, seen) = recording_server().await;
        let state = tempfile::tempdir().unwrap();
        let roots = tempfile::tempdir().unwrap();
        std::fs::create_dir(roots.path().join("w")).unwrap();
        let key = HostKey::generate();
        key.save(state.path()).unwrap();
        HostConfig {
            server_url: url,
            server_id: "srv_TEST".into(),
            server_pubkey: HostKey::generate().public_key_b64(),
            host_id: "hst_TEST".into(),
            key_id: key.key_id.clone(),
        }
        .save(state.path())
        .unwrap();
        let config: RuntimeConfig = toml::from_str(&format!(
            r#"
workspace_roots = ["{}"]
[[providers]]
id = "shell"
command = "/bin/sh"
args = ["-c", "(trap '' HUP; exec sleep 1000) & echo bg:$!; wait"]
"#,
            roots.path().display()
        ))
        .unwrap();
        let host = Host::new(state.path(), config).unwrap();
        *host.token.write().await = Some("sht_test".into());
        host.link_up.send_replace(true);

        host.clone()
            .handle(Command::Start {
                session: "ags_SHUTDOWN".into(),
                workspace: "w".into(),
                provider: "shell".into(),
                interaction: Some("terminal".into()),
                terminal: Size { cols: 80, rows: 24 },
                mcp: Vec::new(),
                context: false,
                resume: None,
                provider_credential: None,
                credentials: None,
                model: None,
                permission_mode: None,
                spawn: false,
                resumed_from: None,
                child_of: None,
                cwd: None,
                typed_input: None,
                terminal_brightness: None,
            })
            .await;
        let s = host.session("ags_SHUTDOWN").expect("the session started");
        let pid = {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            loop {
                let out = match s.events.ring.lock().unwrap().read(0, BATCH) {
                    Read::Data { bytes, .. } => String::from_utf8_lossy(&bytes).into_owned(),
                    _ => String::new(),
                };
                if let Some(pid) = out
                    .split("bg:")
                    .nth(1)
                    .and_then(|r| r.split_whitespace().next())
                    .and_then(|p| p.parse::<i32>().ok())
                {
                    break pid;
                }
                assert!(std::time::Instant::now() < deadline, "no pid in {out:?}");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        assert!(alive(pid));
        // The uploader is live: it has reported the session running.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !seen
            .lock()
            .unwrap()
            .iter()
            .any(|(_, b)| b["status"] == "running")
        {
            assert!(std::time::Instant::now() < deadline, "never posted running");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        host.shutdown(Duration::from_millis(300)).await;

        assert!(
            s.events.ended.lock().unwrap().is_some(),
            "the session ended"
        );
        assert!(
            !alive(pid),
            "the child that ignored SIGHUP survived the shutdown"
        );
        // Give a stray uploader every chance to post the ending.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let endings: Vec<_> = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, b)| {
                b["status"].is_string() && b["status"] != "running" && b["status"] != "starting"
            })
            .cloned()
            .collect();
        assert!(
            endings.is_empty(),
            "a shutdown posted an ending: {endings:?}"
        );
        assert_eq!(
            read_table(state.path()).sessions,
            vec!["ags_SHUTDOWN".to_string()],
            "sessions.json must keep it for the next hello"
        );
    }

    /// Decision 151 N2: at start, a person's host ends what carries the tag
    /// of a session `sessions.json` lists, and nothing else of the account's.
    #[test]
    #[cfg(unix)]
    fn a_start_ends_a_dead_sessions_tagged_survivors_only() {
        use std::os::unix::process::ExitStatusExt;
        let state = tempfile::tempdir().unwrap();
        let nonce = format!(
            "{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let (dead, live) = (format!("ags_N2DEAD{nonce}"), format!("ags_N2LIVE{nonce}"));
        std::fs::write(
            state.path().join(SESSIONS_FILE),
            serde_json::to_vec(&json!({ "sessions": [dead] })).unwrap(),
        )
        .unwrap();
        let sleep = |tag: Option<&str>| {
            let mut c = std::process::Command::new("sleep");
            c.arg("30").env_remove(crate::platform::SESSION_TAG);
            if let Some(tag) = tag {
                c.env(crate::platform::SESSION_TAG, tag);
            }
            c.spawn().unwrap()
        };
        let mut survivor = sleep(Some(&dead));
        let mut other_session = sleep(Some(&live));
        let mut untagged = sleep(None);
        // /proc shows the new environment once exec has happened.
        let deadline = Instant::now() + Duration::from_secs(5);
        while crate::platform::tagged_processes(&dead).unwrap().is_empty() {
            assert!(Instant::now() < deadline, "the tagged process never showed");
            std::thread::sleep(Duration::from_millis(20));
        }

        assert_eq!(end_survivors(&read_table(state.path()).sessions), 1);
        assert_eq!(survivor.wait().unwrap().signal(), Some(9));
        std::thread::sleep(Duration::from_millis(100));
        assert!(other_session.try_wait().unwrap().is_none());
        assert!(untagged.try_wait().unwrap().is_none());
        for mut c in [other_session, untagged] {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    /// A host on the recording server with `providers`, its link up.
    async fn test_host(
        providers: Vec<Arc<dyn Provider>>,
    ) -> (
        Arc<Host>,
        Arc<Mutex<Vec<(String, serde_json::Value)>>>,
        tempfile::TempDir,
        tempfile::TempDir,
    ) {
        test_host_with(providers, "").await
    }

    async fn test_host_with(
        providers: Vec<Arc<dyn Provider>>,
        extra_config: &str,
    ) -> (
        Arc<Host>,
        Arc<Mutex<Vec<(String, serde_json::Value)>>>,
        tempfile::TempDir,
        tempfile::TempDir,
    ) {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let (url, seen) = recording_server().await;
        let state = tempfile::tempdir().unwrap();
        let roots = tempfile::tempdir().unwrap();
        std::fs::create_dir(roots.path().join("w")).unwrap();
        let key = HostKey::generate();
        key.save(state.path()).unwrap();
        HostConfig {
            server_url: url,
            server_id: "srv_TEST".into(),
            server_pubkey: HostKey::generate().public_key_b64(),
            host_id: "hst_TEST".into(),
            key_id: key.key_id.clone(),
        }
        .save(state.path())
        .unwrap();
        let config: RuntimeConfig = toml::from_str(&format!(
            "workspace_roots = [{:?}]\nmax_sessions = 2\n{extra_config}",
            roots.path().display().to_string()
        ))
        .unwrap();
        let host = Host::with_providers(
            state.path(),
            config,
            providers,
            None,
            storm_diag::Ring::default(),
        )
        .unwrap();
        *host.token.write().await = Some("sht_test".into());
        host.link_up.send_replace(true);
        (host, seen, state, roots)
    }

    /// 136a: with isolation on, a host that cannot isolate a session
    /// starts none, rather than run it as its own account.
    #[tokio::test]
    async fn with_isolation_on_no_session_starts_as_the_host_account() {
        let (host, seen, _state, _roots) = test_host_with(
            vec![Arc::new(crate::fake::FakeProvider::new())],
            "isolation = \"per-session\"",
        )
        .await;
        host.dispatch(1, start("ags_ISO", "fake"));
        eventually("the start was reported failed", || {
            seen.lock()
                .unwrap()
                .iter()
                .any(|(path, b)| path.contains("ags_iso") && b["end_reason"] == "start_failure")
        })
        .await;
        assert!(host.session("ags_ISO").is_none());

        let (host, _seen, _state, _roots) =
            test_host(vec![Arc::new(crate::fake::FakeProvider::new())]).await;
        host.dispatch(1, start("ags_OFF", "fake"));
        eventually("with isolation off it starts", || {
            host.session("ags_OFF").is_some()
        })
        .await;
    }

    /// A start Storm has given up on (its link went down before the host
    /// reported it, or it waited past the deadline) is dropped when the
    /// host asks before running it: nothing runs and nothing more is
    /// posted. One Storm still wants runs as before.
    #[tokio::test]
    async fn a_start_storm_no_longer_wants_never_runs() {
        UNWANTED_STARTS.lock().unwrap().push("ags_late".into());
        let (host, seen, _state, _roots) =
            test_host(vec![Arc::new(crate::fake::FakeProvider::new())]).await;
        host.dispatch(7, start("ags_LATE", "fake"));
        host.dispatch(8, start("ags_WANTED", "fake"));
        eventually("the wanted one runs", || {
            host.session("ags_WANTED").is_some()
        })
        .await;
        eventually("the late one asked", || {
            seen.lock()
                .unwrap()
                .iter()
                .any(|(p, b)| p.ends_with("/ags_late/status") && b["status"] == "starting")
        })
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(host.session("ags_LATE").is_none(), "never ran");
        assert!(!host.starting.lock().unwrap().contains_key("ags_LATE"));
        let late: Vec<serde_json::Value> = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(p, _)| p.contains("/ags_late/"))
            .map(|(_, b)| b.clone())
            .collect();
        assert_eq!(late, [json!({"status": "starting"})], "only the question");
    }

    /// A host whose `shell` runs `args` through a fake isolation helper,
    /// which starts it on the terminal it is handed, as the helper would.
    #[cfg(target_os = "linux")]
    async fn isolated_host(
        program: &str,
        args: &[&str],
    ) -> (
        Arc<Host>,
        Arc<Mutex<Vec<(String, serde_json::Value)>>>,
        crate::isolation::fake::FakeHelper,
        tempfile::TempDir,
        tempfile::TempDir,
    ) {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let (url, seen) = recording_server().await;
        let state = tempfile::tempdir().unwrap();
        let roots = tempfile::tempdir().unwrap();
        std::fs::create_dir(roots.path().join("w")).unwrap();
        let key = HostKey::generate();
        key.save(state.path()).unwrap();
        HostConfig {
            server_url: url,
            server_id: "srv_TEST".into(),
            server_pubkey: HostKey::generate().public_key_b64(),
            host_id: "hst_TEST".into(),
            key_id: key.key_id.clone(),
        }
        .save(state.path())
        .unwrap();
        let config: RuntimeConfig = toml::from_str(&format!(
            "workspace_roots = [{:?}]\nisolation = \"per-session\"\n",
            roots.path().display().to_string()
        ))
        .unwrap();
        let helper = crate::isolation::fake::FakeHelper::start(state.path(), program);
        let shell = crate::cli::CliProvider::new(
            crate::provider::ProviderId::new("shell").unwrap(),
            "/bin/sh",
            args.iter().copied(),
        )
        .isolated(helper.link(state.path()));
        let host = Host::with_providers(
            state.path(),
            config,
            vec![Arc::new(shell)],
            Some(helper.link(state.path())),
            storm_diag::Ring::default(),
        )
        .unwrap();
        // As if its self-test had passed (136j); `run` reports changes.
        helper.status.settle(Ok(()));
        tokio::spawn(host.clone().report_isolation_changes());
        *host.token.write().await = Some("sht_test".into());
        host.link_up.send_replace(true);
        (host, seen, helper, state, roots)
    }

    /// A host whose one provider is `id`, with `env` from its env file,
    /// started through a fake isolation helper running `/bin/sh -c 'sleep 30'`.
    #[cfg(target_os = "linux")]
    async fn isolated_host_for(
        id: &str,
        env: &[(&str, &str)],
    ) -> (
        Arc<Host>,
        Arc<Mutex<Vec<(String, serde_json::Value)>>>,
        crate::isolation::fake::FakeHelper,
        tempfile::TempDir,
        tempfile::TempDir,
    ) {
        isolated_host_with(id, "/bin/sleep", &[], env).await
    }

    /// An isolated host whose one provider is `id`: the fake helper runs
    /// `program` with `args` and the launch's own arguments after them.
    #[cfg(target_os = "linux")]
    async fn isolated_host_with(
        id: &str,
        program: &str,
        args: &[&str],
        env: &[(&str, &str)],
    ) -> (
        Arc<Host>,
        Arc<Mutex<Vec<(String, serde_json::Value)>>>,
        crate::isolation::fake::FakeHelper,
        tempfile::TempDir,
        tempfile::TempDir,
    ) {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let (url, seen) = recording_server().await;
        let state = tempfile::tempdir().unwrap();
        let roots = tempfile::tempdir().unwrap();
        std::fs::create_dir(roots.path().join("w")).unwrap();
        let key = HostKey::generate();
        key.save(state.path()).unwrap();
        HostConfig {
            server_url: url,
            server_id: "srv_TEST".into(),
            server_pubkey: HostKey::generate().public_key_b64(),
            host_id: "hst_TEST".into(),
            key_id: key.key_id.clone(),
        }
        .save(state.path())
        .unwrap();
        let config: RuntimeConfig = toml::from_str(&format!(
            "workspace_roots = [{:?}]\nisolation = \"per-session\"\n",
            roots.path().display().to_string()
        ))
        .unwrap();
        let helper = crate::isolation::fake::FakeHelper::start(state.path(), program);
        let provider = crate::cli::CliProvider::new(
            crate::provider::ProviderId::new(id).unwrap(),
            "/bin/sh",
            args.iter().copied(),
        )
        .with_env(env.iter().map(|(k, v)| (k.to_string(), v.to_string())))
        .isolated(helper.link(state.path()));
        let host = Host::with_providers(
            state.path(),
            config,
            vec![Arc::new(provider)],
            Some(helper.link(state.path())),
            storm_diag::Ring::default(),
        )
        .unwrap();
        // As if its self-test had passed (136j); `run` reports changes.
        helper.status.settle(Ok(()));
        tokio::spawn(host.clone().report_isolation_changes());
        *host.token.write().await = Some("sht_test".into());
        host.link_up.send_replace(true);
        (host, seen, helper, state, roots)
    }

    /// An isolated host whose Claude Code runs `script` through the fake
    /// helper, which leases `uid` (this account's when none), and which
    /// also serves the host's shared socket.
    #[cfg(target_os = "linux")]
    async fn isolated_script_host(
        script: &str,
        uid: Option<u32>,
    ) -> (
        Arc<Host>,
        Arc<Mutex<Vec<(String, serde_json::Value)>>>,
        crate::isolation::fake::FakeHelper,
        tempfile::TempDir,
        tempfile::TempDir,
    ) {
        let fixture = isolated_host_with(
            "claude-code",
            "/bin/sh",
            &["-c", script],
            &[("ANTHROPIC_API_KEY", "sk")],
        )
        .await;
        fixture.2.seen.lock().unwrap().lease_uid = uid;
        let listener = fixture.0.bind_socket().unwrap();
        tokio::spawn(fixture.0.clone().serve_socket(listener, None));
        fixture
    }

    #[cfg(target_os = "linux")]
    fn me() -> u32 {
        rustix::process::getuid().as_raw()
    }

    /// A harness line with `handle` on `socket`, from this process: the
    /// host itself, never one of a session's.
    #[cfg(target_os = "linux")]
    async fn report_from_here(socket: PathBuf, handle: String) {
        tokio::task::spawn_blocking(move || {
            let _ = crate::harness::send(
                socket.into_os_string(),
                handle,
                "55555555-5555-4555-8555-555555555555".into(),
            );
        })
        .await
        .unwrap();
    }

    /// 136i, accepted: on an isolated host a session's own hook reaches the
    /// host on the session's own socket, made in its directory before the
    /// helper started it, from the user the session was leased and under
    /// the leader the helper handed back.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(target_os = "linux")]
    async fn an_isolated_sessions_own_hook_is_taken_on_its_own_socket() {
        use std::os::unix::fs::{FileTypeExt, PermissionsExt};
        let id = "44444444-4444-4444-8444-444444444444";
        let script = format!("{}; exec sleep 1000", probe(&format!("send {id}"), false));
        let (host, _seen, helper, state, _roots) = isolated_script_host(&script, None).await;
        host.clone()
            .handle(harness_start("ags_OWN", "claude-code", None, false))
            .await;
        wait_for("its id", || {
            harness_id(&host, "ags_OWN").as_deref() == Some(id)
        })
        .await;
        assert!(refusals(&host, "ags_OWN").is_empty());
        let dir = state.path().join("sessions/ags_OWN");
        let md = std::fs::symlink_metadata(dir.join("mcp.sock")).unwrap();
        assert!(md.file_type().is_socket());
        assert_eq!(md.permissions().mode() & 0o777, 0o660);
        assert!(dir.join("inbox").is_dir(), "its inbox, made before start");
        let launch = helper.seen.lock().unwrap().launches[0].clone();
        let sock = dir.join("mcp.sock").display().to_string();
        assert!(
            launch["env"]
                .as_array()
                .unwrap()
                .iter()
                .any(|kv| kv[0] == crate::mcp::SOCKET_ENV && kv[1] == sock.as_str()),
            "{launch}"
        );
        host.shutdown(Duration::from_millis(200)).await;
    }

    /// The start the server sends a child (134-5, 145), as the shared
    /// vector pins it.
    fn spawned_start() -> Command {
        let vector: serde_json::Value =
            serde_json::from_str(include_str!("../../../docs/spawned-start-vectors.json")).unwrap();
        serde_json::from_value::<Envelope>(vector["start"].clone())
            .unwrap()
            .command
    }

    #[cfg(target_os = "linux")]
    fn git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    /// 134-5 and 145, the host's half of the full flow (api.rs has the
    /// server's): the start the server sends a child reaches an isolated
    /// host, the helper makes the child a W2 clone of its parent's
    /// workspace with real git between `prepare` and `start`, and the child
    /// runs in it, at the parent's `HEAD`, without the parent's uncommitted
    /// files, with its model's flag and the spawned opening prompt. Its
    /// first `running` report
    /// says what it starts from, and the host's next inventory names its
    /// directory under the name the server records it by (WS-9).
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(target_os = "linux")]
    async fn a_childs_start_runs_it_in_its_own_clone() {
        let out = tempfile::tempdir().unwrap();
        let o = out.path().display();
        let script = format!(
            "pwd > {o}/pwd; /usr/bin/git rev-parse HEAD > {o}/head; ls -A > {o}/ls; \
             /usr/bin/git remote > {o}/remotes; printf '%s\\n' \"$@\" > {o}/args; exec sleep 1000"
        );
        let (host, seen, helper, _state, roots) = isolated_script_host(&script, None).await;
        let parent = roots.path().join("w");
        git(&parent, &["init", "-q", "-b", "main"]);
        std::fs::write(parent.join("README.md"), "committed\n").unwrap();
        git(&parent, &["add", "README.md"]);
        git(
            &parent,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "-m",
                "one",
            ],
        );
        let head = git(&parent, &["rev-parse", "HEAD"]);
        std::fs::write(parent.join("untracked.txt"), "never copied\n").unwrap();
        std::fs::write(parent.join("README.md"), "uncommitted\n").unwrap();
        let children = tempfile::tempdir().unwrap();
        helper.seen.lock().unwrap().children_root = Some(children.path().to_path_buf());

        host.clone().handle(spawned_start()).await;
        wait_for("the child's arguments", || out.path().join("args").exists()).await;
        wait_for("its first running report", || {
            seen.lock()
                .unwrap()
                .iter()
                .any(|(p, b)| p.ends_with("/sessions/ags_child/status") && b["status"] == "running")
        })
        .await;
        let read = |f: &str| std::fs::read_to_string(out.path().join(f)).unwrap();
        let made = children.path().join("ags_CHILD/workspace");
        assert_eq!(read("pwd").trim(), made.display().to_string());
        assert_eq!(read("head").trim(), head);
        let mut ls: Vec<String> = read("ls").lines().map(str::to_string).collect();
        ls.sort();
        assert_eq!(ls, [".git", "README.md"], "only committed history");
        assert_eq!(
            std::fs::read_to_string(made.join("README.md")).unwrap(),
            "committed\n"
        );
        assert_eq!(
            read("remotes").trim(),
            "",
            "nothing points back at the parent"
        );
        let args: Vec<String> = read("args").lines().map(str::to_string).collect();
        assert_eq!(
            args.last().map(String::as_str),
            Some(crate::mcp::SPAWNED_OPENING_PROMPT)
        );
        let at = args.iter().position(|a| a == "--model").unwrap();
        assert_eq!(
            args[at + 1],
            "haiku",
            "the vector's model, as Claude Code's flag"
        );
        assert_eq!(
            helper.seen.lock().unwrap().ops,
            [
                "lease ags_CHILD",
                "prepare ags_CHILD",
                "child_create ags_CHILD",
                "start ags_CHILD"
            ]
        );
        let running = seen
            .lock()
            .unwrap()
            .iter()
            .find(|(p, b)| p.ends_with("/sessions/ags_child/status") && b["status"] == "running")
            .unwrap()
            .1
            .clone();
        assert_eq!(
            running["child_workspace"],
            serde_json::json!({"mode": "clone", "commit": head, "branch": "main",
                "submodules": false, "large_files": false})
        );
        wait_for("an inventory naming its directory", || {
            seen.lock().unwrap().iter().any(|(p, b)| {
                p == "/v1/runtime/inventory"
                    && b["workspace_paths"]["children/ags_CHILD"] == made.display().to_string()
            })
        })
        .await;
        assert_eq!(
            host.capabilities()["workspaces"],
            serde_json::json!(["w"]),
            "no launch can name a child's workspace"
        );
        host.clone()
            .handle(Command::End {
                session: "ags_CHILD".into(),
            })
            .await;
        wait_for("its end", || host.session("ags_CHILD").is_none()).await;
        assert!(
            host.capabilities()["workspace_paths"]
                .get("children/ags_CHILD")
                .is_none(),
            "an ended child is not reported"
        );
        host.shutdown(Duration::from_millis(200)).await;
    }

    /// One of the shared vector's `child.workspace` commands (137-3 ⋈ 134).
    #[cfg(target_os = "linux")]
    fn child_work(op: &str) -> (Command, serde_json::Value) {
        let vector: serde_json::Value =
            serde_json::from_str(include_str!("../../../docs/spawned-start-vectors.json")).unwrap();
        let v = &vector["child_work"][op];
        let command = serde_json::from_value::<Envelope>(v["command"].clone())
            .unwrap()
            .command;
        (command, v["answer"].clone())
    }

    #[cfg(target_os = "linux")]
    fn keys(v: &serde_json::Value) -> Vec<String> {
        let mut k: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
        k.sort();
        k
    }

    /// The integration of 137-3 with 134-5, the host's half (api.rs has
    /// the server's, `the_full_flow_applies_an_ended_childs_work_by_its_session`):
    /// a child started by the server's `start` works in its W2 clone and
    /// commits, then ends by itself; at its lease end the helper keeps its
    /// workspace for review, and the vector's `child.workspace` commands
    /// export its work, with what it left uncommitted as Storm's commit on
    /// top, and apply it as `storm/<child>` through the helper's own export
    /// and Apply code with real git. The parent's every existing
    /// ref, `HEAD`, index and working tree are as they were; a second Apply
    /// is refused.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(target_os = "linux")]
    async fn an_ended_childs_work_is_exported_and_applied_into_its_parent() {
        let out = tempfile::tempdir().unwrap();
        let o = out.path().display();
        let script = format!(
            "printf 'done\\n' > WORK.md && /usr/bin/git add WORK.md && \
             /usr/bin/git -c user.name=child -c user.email=c@c commit -q -m \"the child's work\" && \
             /usr/bin/git rev-parse HEAD > {o}/tip; printf 'left over\\n' > UNCOMMITTED.md; exit 0"
        );
        let (host, seen, helper, _state, roots) = isolated_script_host(&script, None).await;
        let parent = roots.path().join("w");
        git(&parent, &["init", "-q", "-b", "main"]);
        std::fs::write(parent.join("README.md"), "committed\n").unwrap();
        git(&parent, &["add", "README.md"]);
        let commit = ["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q"];
        git(&parent, &[&commit[..], &["-m", "one"]].concat());
        git(&parent, &["branch", "feature"]);
        git(&parent, &["tag", "v1"]);
        let base = git(&parent, &["rev-parse", "HEAD"]);
        std::fs::write(parent.join("README.md"), "uncommitted\n").unwrap();
        std::fs::write(parent.join("untracked.txt"), "mine\n").unwrap();
        let children = tempfile::tempdir().unwrap();
        helper.seen.lock().unwrap().children_root = Some(children.path().to_path_buf());
        let refs = || {
            git(
                &parent,
                &["for-each-ref", "--format=%(refname) %(objectname)"],
            )
        };
        let state_of = || {
            (
                std::fs::read(parent.join(".git/HEAD")).unwrap(),
                std::fs::read(parent.join(".git/index")).unwrap(),
                std::fs::read_to_string(parent.join("README.md")).unwrap(),
                std::fs::read_to_string(parent.join("untracked.txt")).unwrap(),
            )
        };
        let (refs_before, state_before) = (refs(), state_of());

        host.clone().handle(spawned_start()).await;
        wait_for("the child's commit", || out.path().join("tip").exists()).await;
        wait_for("its lease end", || {
            helper.seen.lock().unwrap().released == ["ags_CHILD"]
        })
        .await;
        let tip = std::fs::read_to_string(out.path().join("tip"))
            .unwrap()
            .trim()
            .to_string();
        assert_ne!(tip, base);

        let answered = |request: &str| {
            let path = format!("/v1/runtime/children/{}", request.to_lowercase());
            let seen = seen.clone();
            move || {
                seen.lock()
                    .unwrap()
                    .iter()
                    .rev()
                    .find(|(p, _)| *p == path)
                    .map(|(_, b)| b.clone())
            }
        };
        let run = |op: &'static str| {
            let host = host.clone();
            let answered = &answered;
            async move {
                let (command, want) = child_work(op);
                let Command::ChildWorkspace { request, .. } = &command else {
                    unreachable!()
                };
                let got = answered(request);
                let before = got().map(|b| b.to_string());
                host.handle(command).await;
                wait_for(op, || got().map(|b| b.to_string()) != before).await;
                (got().unwrap(), want)
            }
        };

        let (listed, want) = run("list").await;
        let record = &listed["answer"]["children"][0];
        assert_eq!(keys(record), keys(&want["children"][0]));
        assert_eq!(
            (
                record["child"].clone(),
                record["parent"].clone(),
                record["stage"].clone()
            ),
            ("ags_CHILD".into(), "ags_PARENT".into(), "ended".into())
        );
        assert_eq!(record["commit"], base);

        let (exported, want) = run("export").await;
        let review = &exported["answer"];
        assert_eq!(keys(review), keys(&want), "{review}");
        let child_tip = tip;
        let tip = review["tip"].as_str().unwrap().to_string();
        assert_ne!(tip, child_tip, "what it left uncommitted is on top");
        assert_eq!(review["base"], base);
        assert_eq!(
            review["commits"],
            serde_json::json!([
                {"id": tip, "subject": storm_runtime_isolation::review::SNAPSHOT_SUBJECT},
                {"id": child_tip, "subject": "the child's work"}
            ])
        );
        assert_eq!(
            review["files"],
            serde_json::json!([
                {"path": "UNCOMMITTED.md", "added": 1, "removed": 0},
                {"path": "WORK.md", "added": 1, "removed": 0}
            ])
        );
        let patch = review["patch"].as_str().unwrap();
        assert!(patch.contains("+done"), "{patch}");
        assert!(patch.contains("+left over"), "{patch}");
        assert_eq!(
            refs(),
            refs_before,
            "an export changes nothing of the parent's"
        );

        let (applied, want) = run("import").await;
        assert_eq!(keys(&applied["answer"]), keys(&want), "{applied}");
        assert_eq!(
            applied["answer"],
            serde_json::json!({"branch": "storm/ags_CHILD", "commit": tip, "child": "ags_CHILD"})
        );
        let mut refs_after: Vec<String> = refs().lines().map(str::to_string).collect();
        refs_after.retain(|r| *r != format!("refs/heads/storm/ags_CHILD {tip}"));
        assert_eq!(refs_after.join("\n"), refs_before, "no existing ref moved");
        assert_eq!(
            state_of(),
            state_before,
            "HEAD, index and working tree as they were"
        );
        assert_eq!(git(&parent, &["show", "storm/ags_CHILD:WORK.md"]), "done");
        assert_eq!(
            git(&parent, &["show", "storm/ags_CHILD:UNCOMMITTED.md"]),
            "left over"
        );

        let (again, _) = run("import").await;
        assert_eq!(again, serde_json::json!({"refused": "branch_exists"}));
        host.shutdown(Duration::from_millis(200)).await;
    }

    /// A child whose workspace the helper will not make never starts and
    /// ends with why (137f): its record names the cap.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(target_os = "linux")]
    async fn a_child_over_its_cap_ends_workspace_cap() {
        let (host, seen, helper, _state, _roots) =
            isolated_script_host("exec sleep 1000", None).await;
        helper.seen.lock().unwrap().child_refusal = Some("workspace_cap".into());
        host.clone().handle(spawned_start()).await;
        wait_for("its failure", || {
            seen.lock().unwrap().iter().any(|(p, b)| {
                p.ends_with("/sessions/ags_child/status")
                    && b["status"] == "failed"
                    && b["end_reason"] == "workspace_cap"
            })
        })
        .await;
        assert!(host.session("ags_CHILD").is_none());
        assert!(
            helper
                .seen
                .lock()
                .unwrap()
                .released
                .contains(&"ags_CHILD".to_string())
        );
    }

    /// A child's workspace is its own user's (WS-1), which only the helper
    /// makes: a host without isolation starts no child, whatever the
    /// server says, and a parent that is no session is refused too.
    #[tokio::test]
    async fn a_child_starts_only_on_an_isolated_host() {
        let (host, seen, _state, _roots) =
            test_host(vec![Arc::new(crate::fake::FakeProvider::new())]).await;
        let mut start = spawned_start();
        if let Command::Start { provider, .. } = &mut start {
            *provider = "fake".into();
        }
        host.dispatch(1, start);
        eventually("the start was reported failed", || {
            seen.lock().unwrap().iter().any(|(path, b)| {
                path.ends_with("/sessions/ags_child/status") && b["end_reason"] == "start_failure"
            })
        })
        .await;
        assert!(host.session("ags_CHILD").is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    #[cfg(target_os = "linux")]
    async fn a_child_needs_a_parent_that_is_a_session() {
        let (host, seen, helper, _state, _roots) =
            isolated_script_host("exec sleep 1000", None).await;
        // Not a session id, none, itself, and a resume (which is never a
        // child's: C7).
        let cases = [
            ("ags_C0", "../etc", false),
            ("ags_C1", "", false),
            ("ags_C2", "ags_C2", false),
            ("ags_C3", "ags_PARENT", true),
        ];
        for (id, parent, resumes) in cases {
            let mut start = spawned_start();
            if let Command::Start {
                session,
                child_of,
                resume,
                ..
            } = &mut start
            {
                *session = id.into();
                *child_of = Some(parent.into());
                if resumes {
                    *resume = Some("11111111-1111-4111-8111-111111111111".into());
                }
            }
            host.clone().handle(start).await;
        }
        let failed = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(p, b)| p.contains("/sessions/ags_c") && b["end_reason"] == "start_failure")
            .count();
        assert_eq!(failed, 4);
        assert!(
            helper.seen.lock().unwrap().ops.is_empty(),
            "no lease was taken"
        );
    }

    /// IT-8: a connection with the session's valid handle, from a user that
    /// is not the one the session was leased, is refused as
    /// `identity_mismatch` — even from inside the session's own tree.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(target_os = "linux")]
    async fn it_8_a_connection_from_another_user_is_refused() {
        let id = "66666666-6666-4666-8666-666666666666";
        let script = format!("{}; exec sleep 1000", probe(&format!("send {id}"), false));
        let (host, seen, _helper, _state, _roots) =
            isolated_script_host(&script, Some(me() + 1)).await;
        host.clone()
            .handle(harness_start("ags_USER", "claude-code", None, false))
            .await;
        wait_for("the refusal", || !refusals(&host, "ags_USER").is_empty()).await;
        assert_eq!(refusals(&host, "ags_USER"), [("harness", "wrong_user")]);
        assert_ne!(harness_id(&host, "ags_USER").as_deref(), Some(id));
        wait_for("the server's audit row", || {
            seen.lock().unwrap().iter().any(|(p, b)| {
                p.ends_with("/sessions/ags_user/identity-refused") && b["reason"] == "wrong_user"
            })
        })
        .await;
        host.shutdown(Duration::from_millis(200)).await;
    }

    /// 136i: a session's handle is good only on its own socket — not the
    /// host's shared one, not another session's — and from the right user
    /// it still has to descend from the session's leader (135b).
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(target_os = "linux")]
    async fn an_isolated_handle_is_good_only_on_its_own_socket_and_under_its_leader() {
        let (host, _seen, _helper, state, _roots) =
            isolated_script_host("exec sleep 1000", None).await;
        for id in ["ags_SA", "ags_SB"] {
            host.clone()
                .handle(harness_start(id, "claude-code", None, false))
                .await;
            wait_for("started", || host.session(id).is_some()).await;
        }
        let (a, b) = (handle_of(&host, "ags_SA"), handle_of(&host, "ags_SB"));
        let own = |s: &str| state.path().join("sessions").join(s).join("mcp.sock");
        report_from_here(crate::mcp::socket_path(state.path()), a.clone()).await;
        report_from_here(own("ags_SB"), a.clone()).await;
        report_from_here(own("ags_SB"), b).await;
        assert_eq!(
            refusals(&host, "ags_SA"),
            [("harness", "wrong_socket"), ("harness", "wrong_socket")]
        );
        // The right socket and the right user, but the host's own process.
        assert_eq!(refusals(&host, "ags_SB"), [("harness", "reached_host")]);
        for s in ["ags_SA", "ags_SB"] {
            assert_ne!(
                harness_id(&host, s).as_deref(),
                Some("55555555-5555-4555-8555-555555555555")
            );
        }
        host.shutdown(Duration::from_millis(200)).await;
    }

    /// IT-7, pasta and the helper: a failure the helper reports, or a
    /// helper that stops answering, drops isolation to `unavailable` at
    /// once and the server hears it; new sessions are refused with
    /// `isolation_unavailable`; one already running keeps running.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(target_os = "linux")]
    async fn it_7_pasta_or_the_helper_gone_refuses_new_sessions_only() {
        for broken in ["no_passt", "helper"] {
            let (host, seen, helper, _state, _roots) =
                isolated_script_host("exec sleep 1000", None).await;
            assert_eq!(
                host.capabilities()["isolation"],
                json!({"state": "verified", "mechanism": "systemd_units", "reason": null})
            );
            host.clone()
                .handle(harness_start("ags_RUN", "claude-code", None, false))
                .await;
            wait_for("running", || host.session("ags_RUN").is_some()).await;
            match broken {
                "no_passt" => helper.seen.lock().unwrap().no_passt = true,
                _ => std::fs::remove_file(&helper.socket).unwrap(),
            }
            host.clone()
                .handle(harness_start("ags_NEXT", "claude-code", None, false))
                .await;
            assert_eq!(
                host.capabilities()["isolation"],
                json!({"state": "unavailable", "mechanism": "systemd_units", "reason": broken}),
                "{broken}"
            );
            eventually("the server told", || {
                seen.lock().unwrap().iter().any(|(p, b)| {
                    p.ends_with("/v1/runtime/inventory") && b["isolation"]["reason"] == broken
                })
            })
            .await;
            host.clone()
                .handle(harness_start("ags_LATER", "claude-code", None, false))
                .await;
            eventually("refused", || {
                seen.lock().unwrap().iter().any(|(p, b)| {
                    p.contains("ags_later") && b["end_reason"] == "isolation_unavailable"
                })
            })
            .await;
            assert!(
                !ops(&helper).iter().any(|o| o == "lease ags_LATER"),
                "{broken}: nothing leased for a refused start"
            );
            let running = host.session("ags_RUN").expect("still there");
            assert!(running.events.ended.lock().unwrap().is_none(), "{broken}");
            host.shutdown(Duration::from_millis(200)).await;
        }
    }

    /// IT-7, the self-test: on a host that does not isolate (the fake
    /// helper runs every session as this account) the real probes run and
    /// the self-test fails, so isolation is `unavailable: self_test` and no
    /// session starts.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(target_os = "linux")]
    async fn it_7_a_failing_self_test_refuses_every_start() {
        let (host, seen, helper, _state, _roots) =
            isolated_script_host("exec sleep 1000", None).await;
        helper.status.set_for_tests_pending();
        assert_eq!(host.capabilities()["isolation"]["reason"], "pending");
        host.clone().isolation_self_test().await;
        assert_eq!(
            host.capabilities()["isolation"],
            json!({"state": "unavailable", "mechanism": "systemd_units", "reason": "self_test"})
        );
        let probes = ops(&helper)
            .iter()
            .filter(|o| o.starts_with("start ags_isoprobe"))
            .count();
        assert_eq!(probes, 2, "both probes ran: {:?}", ops(&helper));
        host.clone()
            .handle(harness_start("ags_NONE", "claude-code", None, false))
            .await;
        eventually("refused", || {
            seen.lock()
                .unwrap()
                .iter()
                .any(|(p, b)| p.contains("ags_none") && b["end_reason"] == "isolation_unavailable")
        })
        .await;
        assert!(!ops(&helper).iter().any(|o| o == "lease ags_NONE"));
        host.shutdown(Duration::from_millis(200)).await;
    }

    /// With isolation off nothing is isolated, and the host says so.
    #[tokio::test]
    async fn with_isolation_off_the_host_reports_isolation_off() {
        let (host, _seen, _state, _roots) = test_host(Vec::new()).await;
        assert_eq!(
            host.capabilities()["isolation"],
            if cfg!(target_os = "linux") {
                json!({"state": "unavailable", "mechanism": null, "reason": "off"})
            } else if cfg!(windows) {
                json!({"state": "unsupported", "mechanism": null, "reason": "windows"})
            } else {
                json!({"state": "unsupported", "mechanism": null, "reason": "macos"})
            }
        );
    }

    /// 151: a host says which account it runs as and the isolation it is
    /// set to.
    #[tokio::test]
    async fn a_host_reports_who_it_runs_as() {
        let (host, _seen, _state, _roots) = test_host(Vec::new()).await;
        let me = crate::platform::current_account();
        assert!(me.is_some(), "the test runner has an account name");
        assert_eq!(
            host.capabilities()["execution"],
            json!({"account": me, "isolation": "off"})
        );
    }

    /// 136i: a pasted image on an isolated host is readable through the
    /// inbox the helper shared, whose modes are left as they are; off it,
    /// as private as before.
    #[test]
    #[cfg(unix)]
    fn an_isolated_sessions_image_is_readable_to_its_session() {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir().unwrap();
        let inbox = t.path().join("sessions/ags_I/inbox");
        assert!(
            write_image(&inbox, "img_A.png", b"x", true).is_err(),
            "no inbox"
        );
        std::fs::create_dir_all(&inbox).unwrap();
        std::fs::set_permissions(&inbox, std::fs::Permissions::from_mode(0o750)).unwrap();
        let path = write_image(&inbox, "img_A.png", b"x", true).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(Path::new(&path)), 0o644);
        assert_eq!(mode(&inbox), 0o750, "the share is kept");
        let private = write_image(&t.path().join("other"), "img_B.png", b"x", false).unwrap();
        assert_eq!(mode(Path::new(&private)), 0o600);
    }

    /// IT-5's half the host decides: on an isolated host a Claude Code
    /// session with no synced token and no API key is refused with
    /// `credential_unavailable`, before any lease: the account's own login
    /// is never what it starts on.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(target_os = "linux")]
    async fn it_5_an_isolated_session_without_a_permitted_credential_never_starts() {
        let (host, seen, helper, state, _roots) = isolated_host_for("claude-code", &[]).await;
        std::fs::create_dir_all(state.path().join("home/.claude")).unwrap();
        std::fs::write(
            state.path().join("home/.claude/.credentials.json"),
            br#"{"claudeAiOauth":{"refreshToken":"r"}}"#,
        )
        .unwrap();
        host.dispatch(1, start("ags_NOCRED", "claude-code"));
        eventually("refused", || {
            seen.lock().unwrap().iter().any(|(path, b)| {
                path.contains("ags_nocred") && b["end_reason"] == "credential_unavailable"
            })
        })
        .await;
        assert!(ops(&helper).is_empty(), "no lease, no start");
        assert!(host.session("ags_NOCRED").is_none());
    }

    /// 136f: an isolated session gets its env file's key in its
    /// environment only, never a refreshable login, never a key in argv,
    /// and its agent's self-updater stays off (136g).
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(target_os = "linux")]
    async fn an_isolated_session_gets_only_the_credentials_136f_permits() {
        let (host, _seen, helper, _state, _roots) = isolated_host_for(
            "claude-code",
            &[
                ("ANTHROPIC_API_KEY", "sk-ant-ENVKEY"),
                ("CLAUDE_CODE_OAUTH_REFRESH_TOKEN", "sk-ant-ort01-REFRESH"),
            ],
        )
        .await;
        host.dispatch(1, start("ags_KEY", "claude-code"));
        eventually("started", || {
            !helper.seen.lock().unwrap().launches.is_empty()
        })
        .await;
        let launch = helper.seen.lock().unwrap().launches[0].clone();
        let env: Vec<(String, String)> = serde_json::from_value(launch["env"].clone()).unwrap();
        assert!(env.contains(&("ANTHROPIC_API_KEY".into(), "sk-ant-ENVKEY".into())));
        assert!(env.contains(&("DISABLE_AUTOUPDATER".into(), "1".into())));
        assert!(!launch.to_string().contains("REFRESH"), "{launch}");
        let args = launch["args"].to_string();
        assert!(!args.contains("sk-ant"), "{args}");
        // The helper's own parser takes the launch the host wrote.
        let parsed =
            storm_runtime_isolation::files::parse_launch(launch.to_string().as_bytes()).unwrap();
        assert!(parsed.resume.is_none());
        assert!(
            parsed
                .env
                .iter()
                .all(|(k, _)| k != "CLAUDE_CODE_OAUTH_REFRESH_TOKEN")
        );
    }

    /// 136e: an isolated resume names the session that had the
    /// conversation, so the helper copies it from that session's kept
    /// files; without one it does not start.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(target_os = "linux")]
    async fn an_isolated_resume_names_its_predecessor() {
        let (host, seen, helper, _state, _roots) =
            isolated_host_for("claude-code", &[("ANTHROPIC_API_KEY", "sk")]).await;
        const C: &str = "0f6c1e2a-1111-4c3b-9a9a-000000000001";
        let resumed = |session: &str, from: Option<&str>| {
            let mut c = start(session, "claude-code");
            if let Command::Start {
                resume,
                resumed_from,
                ..
            } = &mut c
            {
                *resume = Some(C.into());
                *resumed_from = from.map(str::to_string);
            }
            c
        };
        host.dispatch(1, resumed("ags_NOFROM", None));
        eventually("refused", || {
            seen.lock()
                .unwrap()
                .iter()
                .any(|(path, b)| path.contains("ags_nofrom") && b["end_reason"] == "start_failure")
        })
        .await;
        assert!(ops(&helper).is_empty());
        host.dispatch(2, resumed("ags_RES", Some("ags_OLD")));
        eventually("started", || {
            !helper.seen.lock().unwrap().launches.is_empty()
        })
        .await;
        let launch = helper.seen.lock().unwrap().launches[0].clone();
        assert_eq!(
            launch["resume"],
            json!({"from": "ags_OLD", "conversation": C})
        );
        let parsed =
            storm_runtime_isolation::files::parse_launch(launch.to_string().as_bytes()).unwrap();
        assert_eq!(parsed.resume.unwrap().from, "ags_OLD");
    }

    /// 136g: with isolation on, an install never runs as this account; the
    /// helper runs it as the install identity and the host reports what
    /// came back.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(target_os = "linux")]
    async fn an_isolated_host_installs_only_through_the_helper() {
        let (host, seen, helper, state, _roots) =
            isolated_host_for("claude-code", &[("ANTHROPIC_API_KEY", "sk")]).await;
        host.dispatch(
            1,
            Command::AgentInstall {
                job: "agj_ONE".into(),
                agent: "claude-code".into(),
                op: crate::install::Op::Install,
            },
        );
        eventually("reported", || {
            seen.lock().unwrap().iter().any(|(path, b)| {
                path.ends_with("/agents/jobs/agj_one") && b["done"]["version"] == "9.9.9"
            })
        })
        .await;
        assert_eq!(ops(&helper), ["agent_job claude-code install"]);
        assert!(
            !state.path().join("agents/managed").exists(),
            "nothing was installed by this account"
        );
    }

    #[cfg(target_os = "linux")]
    fn ops(helper: &crate::isolation::fake::FakeHelper) -> Vec<String> {
        helper.seen.lock().unwrap().ops.clone()
    }

    /// 136-2: with isolation on, a session starts through the helper, on a
    /// terminal the host keeps the master of: input, output and resize work
    /// as they do today (AC-F4), and the exit status is the helper's.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(target_os = "linux")]
    async fn with_isolation_on_a_session_starts_through_the_helper() {
        let (host, seen, helper, state, _roots) = isolated_host("/bin/sh", &[]).await;
        host.dispatch(1, start("ags_ISO", "shell"));
        eventually("the isolated session started", || {
            host.session("ags_ISO").is_some()
        })
        .await;
        assert_eq!(
            ops(&helper),
            ["lease ags_ISO", "prepare ags_ISO", "start ags_ISO"]
        );
        let s = host.session("ags_ISO").unwrap();
        let said = || match s.events.ring.lock().unwrap().read(0, BATCH) {
            Read::Data { bytes, .. } => String::from_utf8_lossy(&bytes).into_owned(),
            _ => String::new(),
        };
        let launch = helper.seen.lock().unwrap().launches[0].clone();
        let env: Vec<(String, String)> = serde_json::from_value(launch["env"].clone()).unwrap();
        assert!(env.contains(&("STORM_RUNTIME_SESSION".into(), "ags_ISO".into())));
        assert!(env.contains(&("TERM".into(), "xterm-256color".into())));
        assert!(
            !state.path().join("launch/ags_ISO.json").exists(),
            "the launch is gone once the helper has read it"
        );
        host.dispatch(
            2,
            Command::Input {
                session: "ags_ISO".into(),
                data: BASE64.encode(b"echo iso-$((40+2))\n"),
            },
        );
        eventually("the session answered its input", || {
            said().contains("iso-42")
        })
        .await;
        host.dispatch(
            3,
            Command::Resize {
                session: "ags_ISO".into(),
                cols: 101,
                rows: 33,
            },
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
        host.dispatch(
            4,
            Command::Input {
                session: "ags_ISO".into(),
                data: BASE64.encode(b"stty size; exit 3\n"),
            },
        );
        eventually("the exit was reported with its code", || {
            seen.lock().unwrap().iter().any(|(path, b)| {
                path.contains("ags_iso") && b["status"] == "completed" && b["exit_code"] == 3
            })
        })
        .await;
        assert!(said().contains("33 101"), "{}", said());
        eventually("the lease was released", || {
            ops(&helper).last().map(String::as_str) == Some("release ags_ISO")
        })
        .await;
        assert_eq!(
            ops(&helper),
            [
                "lease ags_ISO",
                "prepare ags_ISO",
                "start ags_ISO",
                "end ags_ISO",
                "release ags_ISO"
            ]
        );
    }

    /// Ending an isolated session signals its unit through the helper,
    /// never a process of this host's.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(target_os = "linux")]
    async fn an_isolated_end_goes_through_the_helper() {
        let (host, seen, helper, _state, _roots) = isolated_host("/bin/sleep", &["1000"]).await;
        host.dispatch(1, start("ags_END", "shell"));
        eventually("started", || host.session("ags_END").is_some()).await;
        host.dispatch(
            2,
            Command::End {
                session: "ags_END".into(),
            },
        );
        eventually("reported stopped", || {
            seen.lock()
                .unwrap()
                .iter()
                .any(|(path, b)| path.contains("ags_end") && b["status"] == "stopped")
        })
        .await;
        eventually("released", || {
            ops(&helper).contains(&"release ags_END".to_string())
        })
        .await;
        let ops = ops(&helper);
        // SIGHUP first; `sleep` ends on it, so no SIGKILL follows.
        assert_eq!(
            &ops[3..],
            ["signal ags_END hup", "end ags_END", "release ags_END"]
        );
    }

    /// A start the helper refuses fails, and its lease is given back.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(target_os = "linux")]
    async fn a_refused_isolated_start_fails_and_releases_its_lease() {
        let (host, seen, helper, _state, _roots) = isolated_host("/nonexistent/agent", &[]).await;
        host.dispatch(1, start("ags_NOPE", "shell"));
        eventually("the start was reported failed", || {
            seen.lock()
                .unwrap()
                .iter()
                .any(|(path, b)| path.contains("ags_nope") && b["end_reason"] == "start_failure")
        })
        .await;
        assert!(host.session("ags_NOPE").is_none());
        assert_eq!(
            ops(&helper),
            [
                "lease ags_NOPE",
                "prepare ags_NOPE",
                "start ags_NOPE",
                "release ags_NOPE"
            ]
        );
    }

    fn start(session: &str, provider: &str) -> Command {
        Command::Start {
            session: session.into(),
            workspace: "w".into(),
            provider: provider.into(),
            interaction: Some("terminal".into()),
            terminal: Size { cols: 80, rows: 24 },
            mcp: Vec::new(),
            context: false,
            resume: None,
            provider_credential: None,
            credentials: None,
            model: None,
            permission_mode: None,
            spawn: false,
            resumed_from: None,
            child_of: None,
            cwd: None,
            typed_input: None,
            terminal_brightness: None,
        }
    }

    /// The fake provider under another id, whose `start` first waits for
    /// `gate` (or for `hold`, if the gate never opens).
    struct Gated {
        id: crate::provider::ProviderId,
        gate: Arc<(Mutex<bool>, std::sync::Condvar)>,
        hold: Duration,
        stopped: Arc<AtomicBool>,
    }

    impl Gated {
        fn new(id: &str, hold: Duration) -> Arc<Self> {
            Arc::new(Self {
                id: crate::provider::ProviderId::new(id).unwrap(),
                gate: Arc::new((Mutex::new(false), std::sync::Condvar::new())),
                hold,
                stopped: Arc::new(AtomicBool::new(false)),
            })
        }

        fn open(&self) {
            *self.gate.0.lock().unwrap() = true;
            self.gate.1.notify_all();
        }
    }

    struct Watched(Box<dyn ProviderSession>, Arc<AtomicBool>);

    impl ProviderSession for Watched {
        fn interaction(&mut self) -> Interaction<'_> {
            self.0.interaction()
        }
        fn stop(&mut self, grace: Duration) {
            self.1.store(true, Ordering::SeqCst);
            self.0.stop(grace)
        }
        fn status(&self) -> crate::status::SessionStatus {
            self.0.status()
        }
    }

    impl Provider for Gated {
        fn id(&self) -> &crate::provider::ProviderId {
            &self.id
        }
        fn kind(&self) -> crate::provider::ProviderKind {
            crate::provider::ProviderKind::Fake
        }
        fn interactions(&self) -> &[crate::provider::InteractionKind] {
            &[crate::provider::InteractionKind::Terminal]
        }
        fn available(&self) -> Availability {
            Availability::Available
        }
        fn start(
            &self,
            spec: SessionSpec,
            events: Arc<dyn SessionEvents>,
        ) -> Result<Box<dyn ProviderSession>, crate::provider::StartError> {
            let (open, cvar) = &*self.gate;
            let _ = cvar
                .wait_timeout_while(open.lock().unwrap(), self.hold, |open| !*open)
                .unwrap();
            let inner = crate::fake::FakeProvider::new().start(spec, events)?;
            Ok(Box::new(Watched(inner, self.stopped.clone())))
        }
    }

    fn output(host: &Host, id: &str) -> String {
        host.session(id)
            .map(|s| match s.events.ring.lock().unwrap().read(0, BATCH) {
                Read::Data { bytes, .. } => String::from_utf8_lossy(&bytes).into_owned(),
                _ => String::new(),
            })
            .unwrap_or_default()
    }

    async fn eventually(what: &str, mut cond: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !cond() {
            assert!(std::time::Instant::now() < deadline, "never: {what}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// B-0: a start that never returns costs its own session, not the link.
    /// Another session starts and takes input meanwhile; the hung one is
    /// reported `start_failure` at the deadline; and what its start returns
    /// afterwards is stopped, not adopted.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_hung_start_blocks_neither_the_link_nor_other_sessions() {
        let hung = Gated::new("hung", Duration::from_secs(60));
        let (host, seen, _state, _roots) = test_host(vec![
            hung.clone(),
            Arc::new(crate::fake::FakeProvider::new()),
        ])
        .await;

        host.dispatch(1, start("ags_HUNG", "hung"));
        host.dispatch(2, start("ags_OK", "fake"));
        eventually("the second session started", || {
            host.session("ags_OK").is_some()
        })
        .await;
        host.dispatch(
            3,
            Command::Input {
                session: "ags_OK".into(),
                data: BASE64.encode(b"hi"),
            },
        );
        eventually("the second session echoed its input", || {
            output(&host, "ags_OK").contains("hi")
        })
        .await;
        // An End for the hung session neither blocks nor is lost.
        host.dispatch(
            4,
            Command::End {
                session: "ags_HUNG".into(),
            },
        );

        eventually("the hung start was reported failed", || {
            seen.lock()
                .unwrap()
                .iter()
                .any(|(path, b)| path.contains("ags_hung") && b["end_reason"] == "start_failure")
        })
        .await;
        assert!(host.session("ags_HUNG").is_none());
        // The server hears of the failure before the start's task has
        // dropped its queue.
        eventually("the hung start's queue was dropped", || {
            host.starting.lock().unwrap().is_empty()
        })
        .await;

        hung.open();
        eventually("the late session was stopped", || {
            hung.stopped.load(Ordering::SeqCst)
        })
        .await;
        assert!(
            host.session("ags_HUNG").is_none(),
            "a late start was adopted"
        );
    }

    /// A start in flight across a reconnect is reported in `hello`, so the
    /// server does not take it for lost; and in-flight starts hold their
    /// `max_sessions` slot, so concurrent starts cannot exceed it.
    #[tokio::test(flavor = "multi_thread")]
    async fn starts_in_flight_are_reported_and_hold_their_slot() {
        let slow = Gated::new("slow", Duration::from_secs(60));
        let (host, seen, _state, _roots) = test_host(vec![slow.clone()]).await;

        host.dispatch(1, start("ags_ONE", "slow"));
        host.dispatch(2, start("ags_TWO", "slow"));
        // A duplicate is ignored, not started twice.
        host.dispatch(3, start("ags_ONE", "slow"));
        // max_sessions = 2: a third is refused at once, not at the deadline.
        host.dispatch(4, start("ags_THREE", "slow"));
        eventually("the third start was refused", || {
            seen.lock()
                .unwrap()
                .iter()
                .any(|(path, b)| path.contains("ags_three") && b["end_reason"] == "start_failure")
        })
        .await;

        host.hello().await.unwrap();
        let hello = seen
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(path, _)| path.ends_with("/hello"))
            .map(|(_, b)| b.clone())
            .expect("a hello");
        let mut reported: Vec<_> = hello["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| (s["id"].as_str().unwrap().to_string(), s["status"].clone()))
            .collect();
        reported.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            reported,
            vec![
                ("ags_ONE".to_string(), json!("starting")),
                ("ags_TWO".to_string(), json!("starting")),
            ]
        );

        slow.open();
        eventually("both started", || {
            host.session("ags_ONE").is_some() && host.session("ags_TWO").is_some()
        })
        .await;
        assert!(host.session("ags_THREE").is_none());
    }

    /// B-0: commands for a session that is still starting wait for it, and
    /// then apply in the order they arrived.
    #[tokio::test(flavor = "multi_thread")]
    async fn commands_for_a_starting_session_apply_once_it_starts() {
        let slow = Gated::new("slow", Duration::from_secs(60));
        let ending = Gated::new("ending", Duration::from_secs(60));
        let (host, _seen, _state, _roots) = test_host(vec![slow.clone(), ending.clone()]).await;

        host.dispatch(1, start("ags_SLOW", "slow"));
        for (seq, chunk) in [(2, "a"), (3, "b"), (4, "c")] {
            host.dispatch(
                seq,
                Command::Input {
                    session: "ags_SLOW".into(),
                    data: BASE64.encode(chunk.as_bytes()),
                },
            );
        }
        host.dispatch(5, start("ags_ENDING", "ending"));
        host.dispatch(
            6,
            Command::End {
                session: "ags_ENDING".into(),
            },
        );
        assert!(host.session("ags_SLOW").is_none());

        slow.open();
        ending.open();
        eventually("the queued input arrived in order", || {
            output(&host, "ags_SLOW").contains("abc")
        })
        .await;
        eventually("the queued End stopped its session", || {
            ending.stopped.load(Ordering::SeqCst)
        })
        .await;
        assert!(!slow.stopped.load(Ordering::SeqCst));
    }

    /// A host whose `claude-code` and `opencode` are `/bin/sh` recording
    /// their environment and arguments under `out`, with a provider env file
    /// holding competing credentials, on a server that answers the pull
    /// route with `answers`.
    #[cfg(unix)]
    async fn synced_host(
        answers: &[(u16, String)],
    ) -> (
        Arc<Host>,
        crate::credential::tests::Seen,
        tempfile::TempDir,
        tempfile::TempDir,
    ) {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let (url, seen) =
            crate::credential::tests::stub_server(Arc::new(Mutex::new(answers.to_vec()))).await;
        let state = tempfile::tempdir().unwrap();
        let roots = tempfile::tempdir().unwrap();
        std::fs::create_dir(roots.path().join("w")).unwrap();
        let key = HostKey::generate();
        key.save(state.path()).unwrap();
        HostConfig {
            server_url: url,
            server_id: "srv_TEST".into(),
            server_pubkey: HostKey::generate().public_key_b64(),
            host_id: "hst_TEST".into(),
            key_id: key.key_id.clone(),
        }
        .save(state.path())
        .unwrap();
        let env_file = roots.path().join("claude.env");
        std::fs::write(
            &env_file,
            "ANTHROPIC_API_KEY=sk-ant-api03-ENVFILE\nCLAUDE_CODE_OAUTH_TOKEN=sk-ant-oat01-ENVFILE\n\
             ANTHROPIC_BASE_URL=http://127.0.0.1:9\nCLAUDE_CODE_USE_BEDROCK=1\nDISABLE_TELEMETRY=1\n",
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&env_file, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let out = roots.path().join("out");
        std::fs::create_dir(&out).unwrap();
        let script = format!(
            "env > {o}/env.$STORM_RUNTIME_SESSION; printf '%s\\n' \"$@\" > {o}/args.$STORM_RUNTIME_SESSION; exec sleep 1000",
            o = out.display()
        );
        let mut toml = format!(
            "codex_home = \"storm\"\nworkspace_roots = [{:?}]\n",
            roots.path().display().to_string()
        );
        for id in ["claude-code", "opencode", "codex"] {
            toml.push_str(&format!(
                "[[providers]]\nid = {id:?}\ncommand = \"/bin/sh\"\nargs = [\"-c\", {script:?}, \"sh\"]\nenv_file = {:?}\n",
                env_file.display().to_string()
            ));
        }
        let host = Host::new(state.path(), toml::from_str(&toml).unwrap()).unwrap();
        *host.token.write().await = Some("sht_test".into());
        host.link_up.send_replace(true);
        (host, seen, state, roots)
    }

    #[cfg(unix)]
    fn synced_start(session: &str, provider: &str, kind: Option<&str>) -> Command {
        Command::Start {
            session: session.into(),
            workspace: "w".into(),
            provider: provider.into(),
            interaction: Some("terminal".into()),
            terminal: Size { cols: 80, rows: 24 },
            mcp: Vec::new(),
            context: false,
            resume: None,
            provider_credential: kind.map(str::to_string),
            model: None,
            permission_mode: None,
            spawn: false,
            resumed_from: None,
            child_of: None,
            cwd: None,
            typed_input: None,
            terminal_brightness: None,
            credentials: None,
        }
    }

    #[cfg(unix)]
    fn recorded(roots: &Path, what: &str, session: &str) -> Option<String> {
        std::fs::read_to_string(roots.join("out").join(format!("{what}.{session}"))).ok()
    }

    #[cfg(unix)]
    fn start_failed(seen: &crate::credential::tests::Seen, session: &str) -> bool {
        seen.lock().unwrap().iter().any(|(m, p, _, b)| {
            m == "POST" && p.ends_with(&format!("/{session}/status")) && b.contains("start_failure")
        })
    }

    #[cfg(unix)]
    fn files_holding(dir: &Path, needle: &str) -> Vec<PathBuf> {
        let mut hits = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            for entry in std::fs::read_dir(&d).into_iter().flatten().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if std::fs::read(&path)
                    .is_ok_and(|b| String::from_utf8_lossy(&b).contains(needle))
                {
                    hits.push(path);
                }
            }
        }
        hits
    }

    /// AC-TS7, AC-TS11, AC-TS18 (runtime half): a synced start pulls the
    /// token on the host token, gives it to the CLI as its env only, strips
    /// the competing credentials, pins the settings, and writes it nowhere.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(unix)]
    async fn a_synced_start_runs_on_the_pulled_token_and_nothing_else() {
        use crate::credential::tests::{CANARY, ok_body};
        let (host, seen, state, roots) = synced_host(&[(200, ok_body(CANARY))]).await;
        assert_eq!(
            host.capabilities()["provider_credentials"],
            serde_json::json!([crate::credential::KIND])
        );
        host.clone()
            .handle(synced_start(
                "ags_SYNC",
                "claude-code",
                Some(crate::credential::KIND),
            ))
            .await;
        wait_for("the CLI's env", || {
            recorded(roots.path(), "args", "ags_SYNC").is_some_and(|a| a.contains("--settings"))
        })
        .await;
        let env = recorded(roots.path(), "env", "ags_SYNC").unwrap();
        let lines: Vec<&str> = env.lines().collect();
        assert!(lines.contains(&format!("CLAUDE_CODE_OAUTH_TOKEN={CANARY}").as_str()));
        assert!(
            lines.contains(&"DISABLE_TELEMETRY=1"),
            "non-credential env-file values stay"
        );
        for name in crate::credential::ENV_REMOVE {
            assert!(
                !lines.iter().any(|l| l.starts_with(&format!("{name}="))),
                "{name} reached the CLI"
            );
        }
        assert!(!env.contains("ENVFILE"));

        let pull: Vec<_> = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, ..)| m == "GET")
            .cloned()
            .collect();
        assert_eq!(pull.len(), 1);
        assert_eq!(
            pull[0].1,
            "/v1/runtime/sessions/ags_SYNC/provider-credential"
        );
        assert_eq!(pull[0].2, "bearer sht_test");

        let args = recorded(roots.path(), "args", "ags_SYNC").unwrap();
        assert!(!args.contains(CANARY), "never argv");
        let lines: Vec<&str> = args.lines().collect();
        let at = lines.iter().position(|l| *l == "--settings").unwrap();
        let settings: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(lines[at + 1]).unwrap()).unwrap();
        assert_eq!(settings["apiKeyHelper"], "");
        assert_eq!(
            settings["env"]["ANTHROPIC_BASE_URL"],
            "https://api.anthropic.com"
        );
        assert_eq!(settings["env"]["ANTHROPIC_API_KEY"], "");
        assert!(settings["hooks"]["SessionStart"].is_array());

        assert_eq!(
            files_holding(state.path(), "STORMCANARY"),
            Vec::<PathBuf>::new()
        );
        let session_dir = crate::mcp::session_dir(state.path(), "ags_SYNC");
        host.handle_now(Command::End {
            session: "ags_SYNC".into(),
        });
        wait_for("the session's directory to go", || !session_dir.exists()).await;
        host.shutdown(Duration::from_millis(200)).await;
    }

    /// AM70: a start that names no credential is the native path,
    /// byte-for-byte as before.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(unix)]
    async fn an_unsynced_start_keeps_the_env_file_and_pulls_nothing() {
        let (host, seen, _state, roots) = synced_host(&[(500, "{}".into())]).await;
        host.clone()
            .handle(synced_start("ags_NATIVE", "claude-code", None))
            .await;
        wait_for("the CLI's env", || {
            recorded(roots.path(), "args", "ags_NATIVE").is_some_and(|a| a.contains("--settings"))
        })
        .await;
        let env = recorded(roots.path(), "env", "ags_NATIVE").unwrap();
        assert!(env.contains("CLAUDE_CODE_OAUTH_TOKEN=sk-ant-oat01-ENVFILE"));
        assert!(env.contains("ANTHROPIC_API_KEY=sk-ant-api03-ENVFILE"));
        assert!(!seen.lock().unwrap().iter().any(|(m, ..)| m == "GET"));
        let args = recorded(roots.path(), "args", "ags_NATIVE").unwrap();
        let lines: Vec<&str> = args.lines().collect();
        let at = lines.iter().position(|l| *l == "--settings").unwrap();
        let settings: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(lines[at + 1]).unwrap()).unwrap();
        assert!(settings.get("env").is_none() && settings.get("apiKeyHelper").is_none());
        host.shutdown(Duration::from_millis(200)).await;
    }

    /// 165-3: a start that says the session has ssh credentials gets its own
    /// agent socket and `SSH_AUTH_SOCK`; an older server's start changes
    /// nothing, and the socket goes with the session.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(unix)]
    async fn an_ssh_start_gets_its_own_agent_socket_and_an_old_start_none() {
        use std::os::unix::fs::PermissionsExt;
        let (host, _seen, state, roots) = synced_host(&[]).await;
        assert_eq!(
            host.capabilities()["credentials"],
            json!(["ssh", "secret", "http"])
        );
        let mut asked = synced_start("ags_SSH", "claude-code", None);
        if let Command::Start { credentials, .. } = &mut asked {
            *credentials = Some(StartCredentials {
                ssh: true,
                http: Vec::new(),
            });
        }
        host.clone().handle(asked).await;
        host.clone()
            .handle(synced_start("ags_NOSSH", "claude-code", None))
            .await;
        for id in ["ags_SSH", "ags_NOSSH"] {
            wait_for("the CLI's env", || {
                recorded(roots.path(), "env", id)
                    .is_some_and(|e| e.contains("STORM_RUNTIME_SESSION"))
            })
            .await;
        }
        let socket = crate::mcp::session_dir(state.path(), "ags_SSH").join("ssh-agent.sock");
        let env = recorded(roots.path(), "env", "ags_SSH").unwrap();
        assert!(
            env.lines()
                .any(|l| l == format!("SSH_AUTH_SOCK={}", socket.display())),
            "{env}"
        );
        assert_eq!(
            std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let env = recorded(roots.path(), "env", "ags_NOSSH").unwrap();
        assert!(!env.contains("ssh-agent.sock"), "{env}");
        assert!(
            !crate::mcp::session_dir(state.path(), "ags_NOSSH")
                .join("ssh-agent.sock")
                .exists()
        );
        host.forget_mcp("ags_SSH");
        assert!(!socket.exists());
        assert!(host.ssh_agents.lock().unwrap().is_empty());
        host.shutdown(Duration::from_millis(200)).await;
    }

    /// 165-6: a start naming http credentials gets a loopback broker and a
    /// base URL for each valid name; an older server's start gets none, and
    /// the listener goes with the session.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(unix)]
    async fn an_http_start_gets_a_broker_base_url_and_an_old_start_none() {
        let (host, _seen, _state, roots) = synced_host(&[]).await;
        let mut asked = synced_start("agh_HTTP", "claude-code", None);
        if let Command::Start { credentials, .. } = &mut asked {
            *credentials = Some(StartCredentials {
                ssh: false,
                http: vec!["GH".into(), "bad/name".into()],
            });
        }
        host.clone().handle(asked).await;
        host.clone()
            .handle(synced_start("agh_NONE", "claude-code", None))
            .await;
        for id in ["agh_HTTP", "agh_NONE"] {
            wait_for("the CLI's env", || {
                recorded(roots.path(), "env", id)
                    .is_some_and(|e| e.contains("STORM_RUNTIME_SESSION"))
            })
            .await;
        }
        let env = recorded(roots.path(), "env", "agh_HTTP").unwrap();
        let line = env
            .lines()
            .find(|l| l.starts_with("STORM_CRED_GH="))
            .unwrap_or_else(|| panic!("{env}"));
        assert!(
            line.contains("http://127.0.0.1:") && line.ends_with("/GH"),
            "{line}"
        );
        assert!(!env.contains("STORM_CRED_bad"), "{env}");
        let none = recorded(roots.path(), "env", "agh_NONE").unwrap();
        assert!(!none.contains("STORM_CRED_"), "{none}");
        assert_eq!(host.http_brokers.lock().unwrap().len(), 1);
        host.forget_mcp("agh_HTTP");
        assert!(host.http_brokers.lock().unwrap().is_empty());
        host.shutdown(Duration::from_millis(200)).await;
    }

    #[test]
    fn a_start_names_its_credentials_or_nothing() {
        let parse = |extra: serde_json::Value| -> Command {
            let mut v = json!({"type": "start", "session": "ags_X", "workspace": "w",
                "provider": "shell", "terminal": {"cols": 80, "rows": 24}});
            v.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            serde_json::from_value(v).unwrap()
        };
        let ssh = |c: Command| match c {
            Command::Start { credentials, .. } => credentials.map(|c| c.ssh),
            _ => unreachable!(),
        };
        assert_eq!(ssh(parse(json!({}))), None);
        assert_eq!(
            ssh(parse(json!({"credentials": {"ssh": true}}))),
            Some(true)
        );
        assert_eq!(ssh(parse(json!({"credentials": {}}))), Some(false));
    }

    /// 145a: a start from an older server still carrying `spawn_asks`
    /// parses, and no session writes asks: a parent that may start agents
    /// gets the Claude Code settings a plain session gets, with no
    /// `permissions` of Storm's but 147c's, and an OpenCode config naming no
    /// spawn tool.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(unix)]
    async fn no_start_writes_spawn_asks() {
        let (host, _seen, _state, roots) = synced_host(&[]).await;
        let storm = crate::mcp::McpGrant {
            id: "storm".into(),
            slug: "storm".into(),
            plugin_origin: None,
        };
        let old = |session: &str, provider: &str| -> Command {
            serde_json::from_value(serde_json::json!({
                "type": "start", "session": session, "workspace": "w", "provider": provider,
                "terminal": {"cols": 80, "rows": 24}, "mcp": [{"id": "storm", "slug": "storm"}],
                "spawn_asks": {"spawned": true},
            }))
            .unwrap()
        };
        host.clone().handle(old("ags_SPAWN", "claude-code")).await;
        host.clone().handle(old("ags_OCSPAWN", "opencode")).await;
        let mut plain = synced_start("ags_PLAIN", "claude-code", None);
        if let Command::Start { mcp, .. } = &mut plain {
            *mcp = vec![storm];
        }
        host.clone().handle(plain).await;
        for id in ["ags_SPAWN", "ags_OCSPAWN", "ags_PLAIN"] {
            wait_for("the CLI's args", || {
                recorded(roots.path(), "args", id).is_some()
            })
            .await;
        }
        let settings = |id: &str| -> serde_json::Value {
            let args = recorded(roots.path(), "args", id).unwrap();
            let lines: Vec<&str> = args.lines().collect();
            let at = lines.iter().position(|l| *l == "--settings").unwrap();
            serde_json::from_str(&std::fs::read_to_string(lines[at + 1]).unwrap()).unwrap()
        };
        let mut allow: Vec<String> = crate::mcp::READ_ALLOWED_TOOLS
            .iter()
            .map(|t| format!("mcp__storm__{t}"))
            .collect();
        allow.extend([
            "mcp__storm__delete_note".into(),
            "mcp__storm__delete_folder".into(),
            "mcp__storm__notify".into(),
            "mcp__storm__cancel_notify".into(),
        ]);
        assert_eq!(
            settings("ags_SPAWN")["permissions"],
            serde_json::json!({"allow": allow}),
            "only the read, 149b's and 161-2's tools"
        );
        assert_eq!(settings("ags_SPAWN"), settings("ags_PLAIN"));
        let env = recorded(roots.path(), "env", "ags_OCSPAWN").unwrap();
        let config = env
            .lines()
            .find_map(|l| l.strip_prefix("OPENCODE_CONFIG_CONTENT="))
            .unwrap();
        let config: serde_json::Value = serde_json::from_str(config).unwrap();
        let mut want = serde_json::json!({"storm_*": "ask", "storm_delete_note": "allow",
            "storm_delete_folder": "allow", "storm_notify": "allow",
            "storm_cancel_notify": "allow"});
        for t in crate::mcp::READ_ALLOWED_TOOLS {
            want[format!("storm_{t}")] = "allow".into();
        }
        assert_eq!(
            config["permission"], want,
            "only the server's own ask and the read, 149b's and 161-2's allows"
        );
        for tool in ["start_agent", "send_message", "end_agent", "wait_agent"] {
            assert!(!env.contains(tool), "{tool}");
        }
        host.shutdown(Duration::from_millis(200)).await;
    }

    /// A-146-1 on the host: a parent launched with spawn on gets its spawn
    /// tools allowed outright, as `permissions.allow` in Claude Code's
    /// `--settings` (re-read before launch) and as allow keys after the
    /// connection's ask in OpenCode's config; a session that cannot spawn
    /// and is not a child gets exactly what it got before, and a spawn
    /// start without Storm's connection allows nothing.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(unix)]
    async fn a_146_1_a_spawning_parent_allows_its_spawn_tools_and_no_other_session_changes() {
        let (host, _seen, _state, roots) = synced_host(&[]).await;
        let start = |session: &str, provider: &str, storm: bool, spawn: bool| -> Command {
            let mcp = if storm {
                serde_json::json!([{"id": "storm", "slug": "storm"}])
            } else {
                serde_json::json!([])
            };
            serde_json::from_value(serde_json::json!({
                "type": "start", "session": session, "workspace": "w", "provider": provider,
                "terminal": {"cols": 80, "rows": 24}, "mcp": mcp, "spawn": spawn,
            }))
            .unwrap()
        };
        for (id, provider, storm, spawn) in [
            ("ags_CCSPAWN", "claude-code", true, true),
            ("ags_OCSPAWN", "opencode", true, true),
            ("ags_CCPLAIN", "claude-code", true, false),
            ("ags_OCPLAIN", "opencode", true, false),
            ("ags_NOSTORM", "claude-code", false, true),
        ] {
            host.clone().handle(start(id, provider, storm, spawn)).await;
        }
        for id in [
            "ags_CCSPAWN",
            "ags_OCSPAWN",
            "ags_CCPLAIN",
            "ags_OCPLAIN",
            "ags_NOSTORM",
        ] {
            wait_for("the CLI's args", || {
                recorded(roots.path(), "args", id).is_some()
            })
            .await;
        }
        let settings = |id: &str| -> serde_json::Value {
            let args = recorded(roots.path(), "args", id).unwrap();
            let lines: Vec<&str> = args.lines().collect();
            let at = lines.iter().position(|l| *l == "--settings").unwrap();
            serde_json::from_str(&std::fs::read_to_string(lines[at + 1]).unwrap()).unwrap()
        };
        let opencode = |id: &str| -> serde_json::Value {
            let env = recorded(roots.path(), "env", id).unwrap();
            serde_json::from_str(
                env.lines()
                    .find_map(|l| l.strip_prefix("OPENCODE_CONFIG_CONTENT="))
                    .unwrap(),
            )
            .unwrap()
        };
        let mut rules: Vec<String> = crate::mcp::SPAWN_ALLOWED_TOOLS
            .iter()
            .map(|t| format!("mcp__storm__{t}"))
            .collect();
        // 149b: every top-level session reading Storm allows its reads and
        // its deletes, never its other writes. 161-2: `notify` too, for any
        // session reading Storm, top-level or child.
        let deletes: Vec<String> = crate::mcp::READ_ALLOWED_TOOLS
            .iter()
            .chain(crate::mcp::DELETE_ALLOWED_TOOLS.iter())
            .chain(crate::mcp::NOTIFY_ALLOWED_TOOLS.iter())
            .map(|t| format!("mcp__storm__{t}"))
            .collect();
        rules.extend(deletes.iter().cloned());
        let plain_rules = deletes.clone();
        // 151 N5: Storm's allows are the only permission setting it writes.
        assert_eq!(
            settings("ags_CCSPAWN")["permissions"],
            serde_json::json!({ "allow": rules })
        );
        let mut parent = settings("ags_CCSPAWN");
        parent["permissions"]["allow"] = serde_json::json!(plain_rules);
        assert_eq!(parent, settings("ags_CCPLAIN"), "nothing else changes");
        assert_eq!(
            settings("ags_CCPLAIN")["permissions"],
            serde_json::json!({ "allow": plain_rules })
        );
        assert!(
            settings("ags_NOSTORM").get("permissions").is_none(),
            "{}",
            settings("ags_NOSTORM")
        );
        let mut want = serde_json::json!({"storm_*": "ask"});
        for t in crate::mcp::SPAWN_ALLOWED_TOOLS {
            want[format!("storm_{t}")] = "allow".into();
        }
        let mut plain = serde_json::json!({"storm_*": "ask"});
        for t in crate::mcp::READ_ALLOWED_TOOLS
            .iter()
            .chain(crate::mcp::DELETE_ALLOWED_TOOLS.iter())
            .chain(crate::mcp::NOTIFY_ALLOWED_TOOLS.iter())
        {
            want[format!("storm_{t}")] = "allow".into();
            plain[format!("storm_{t}")] = "allow".into();
        }
        assert_eq!(opencode("ags_OCSPAWN")["permission"], want);
        assert_eq!(
            opencode("ags_OCPLAIN")["permission"],
            plain,
            "the plain config, with the read and 149b's allows"
        );
        for tool in ["create_note", "update_note"] {
            assert!(
                !recorded(roots.path(), "env", "ags_OCSPAWN")
                    .unwrap()
                    .contains(tool)
            );
            assert!(!settings("ags_CCSPAWN").to_string().contains(tool));
        }
        host.shutdown(Duration::from_millis(200)).await;
    }

    /// A-146-2 on the host: each mode reaches the agent exactly as the
    /// table says (Claude Code's flag before the prompt, OpenCode's
    /// `edit: allow` in Storm's layer even without grants); `default` passes
    /// no flag (151 N5); a mode the agent does not take fails the start and
    /// the CLI never runs.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(unix)]
    async fn a_146_2_a_mode_reaches_the_agent_and_any_other_fails_the_start() {
        let (host, seen, _state, roots) = synced_host(&[]).await;
        let moded = |id: &str, provider: &str, mode: &str| {
            let mut start = synced_start(id, provider, None);
            if let Command::Start {
                permission_mode,
                context,
                ..
            } = &mut start
            {
                *permission_mode = Some(mode.into());
                *context = true;
            }
            start
        };
        for (id, provider, mode) in [
            ("ags_CCEDIT", "claude-code", "accept_edits"),
            ("ags_CCPLAN", "claude-code", "plan"),
            ("ags_CCAUTO", "claude-code", "auto"),
            ("ags_CCDONT", "claude-code", "dont_ask"),
            ("ags_CCBYP", "claude-code", "bypass"),
            ("ags_CCDEF", "claude-code", "default"),
            ("ags_OCEDIT", "opencode", "accept_edits"),
        ] {
            host.clone().handle(moded(id, provider, mode)).await;
        }
        for (id, flag) in [
            ("ags_CCEDIT", Some("acceptEdits")),
            ("ags_CCPLAN", Some("plan")),
            ("ags_CCAUTO", Some("auto")),
            ("ags_CCDONT", Some("dontAsk")),
            ("ags_CCBYP", Some("bypassPermissions")),
            ("ags_CCDEF", None),
        ] {
            wait_for("the CLI's args", || {
                recorded(roots.path(), "args", id).is_some_and(|a| a.contains("--settings"))
            })
            .await;
            let args = recorded(roots.path(), "args", id).unwrap();
            let lines: Vec<&str> = args.lines().collect();
            match flag {
                Some(flag) => {
                    let at = lines
                        .iter()
                        .position(|l| *l == "--permission-mode")
                        .unwrap();
                    assert_eq!(lines[at + 1], flag);
                    let prompt = lines.iter().position(|l| *l == crate::mcp::OPENING_PROMPT);
                    assert!(prompt.is_none_or(|p| at < p), "{args}");
                }
                None => assert!(!args.contains("--permission-mode"), "{args}"),
            }
        }
        wait_for("OpenCode's env", || {
            recorded(roots.path(), "env", "ags_OCEDIT")
                .is_some_and(|e| e.contains("OPENCODE_CONFIG_CONTENT="))
                && recorded(roots.path(), "args", "ags_OCEDIT").is_some()
        })
        .await;
        let env = recorded(roots.path(), "env", "ags_OCEDIT").unwrap();
        let config: serde_json::Value = serde_json::from_str(
            env.lines()
                .find_map(|l| l.strip_prefix("OPENCODE_CONFIG_CONTENT="))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(config["permission"], serde_json::json!({"edit": "allow"}));
        assert!(
            !recorded(roots.path(), "args", "ags_OCEDIT")
                .unwrap()
                .contains("--permission-mode")
        );

        for (id, provider, mode) in [
            ("ags_OCAUTO", "opencode", "auto"),
            ("ags_OCBYP", "opencode", "bypass"),
            ("ags_CXEDIT", "codex", "accept_edits"),
            ("ags_CXBYP", "codex", "bypass"),
            ("ags_BYPASS2", "claude-code", "bypassPermissions"),
            ("ags_CAMEL", "claude-code", "acceptEdits"),
        ] {
            host.clone().handle(moded(id, provider, mode)).await;
            assert!(host.session(id).is_none(), "{id}");
            assert!(start_failed(&seen, id), "{id}");
            assert_eq!(recorded(roots.path(), "args", id), None, "{id}");
        }
        host.shutdown(Duration::from_millis(200)).await;
    }

    /// 151 N5: a start in `default`, named or absent, carries no permission
    /// flag for any agent, so the agent's own config decides; and no Claude
    /// Code session's settings take auto out of its cycle, whatever its
    /// mode.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(unix)]
    async fn a_default_launch_passes_no_permission_flag() {
        let (host, _seen, _state, roots) = synced_host(&[]).await;
        let moded = |id: &str, provider: &str, mode: Option<&str>| {
            let mut start = synced_start(id, provider, None);
            if let Command::Start {
                permission_mode, ..
            } = &mut start
            {
                *permission_mode = mode.map(Into::into);
            }
            start
        };
        let cases = [
            ("ags_NAMED", "claude-code", Some("default")),
            ("ags_ABSENT", "claude-code", None),
            ("ags_EDIT", "claude-code", Some("accept_edits")),
            ("ags_AUTO", "claude-code", Some("auto")),
            ("ags_OCDEF", "opencode", Some("default")),
            ("ags_CXDEF", "codex", None),
        ];
        for (id, provider, mode) in cases {
            host.clone().handle(moded(id, provider, mode)).await;
        }
        for (id, provider, mode) in cases {
            wait_for("the CLI's args", || {
                recorded(roots.path(), "args", id).is_some()
            })
            .await;
            let args = recorded(roots.path(), "args", id).unwrap();
            if mode.is_none_or(|m| m == "default") {
                assert!(!args.contains("--permission-mode"), "{id}: {args}");
            }
            if provider != "claude-code" {
                continue;
            }
            wait_for("the CLI's settings", || {
                recorded(roots.path(), "args", id).is_some_and(|a| a.contains("--settings"))
            })
            .await;
            let args = recorded(roots.path(), "args", id).unwrap();
            let lines: Vec<&str> = args.lines().collect();
            let at = lines.iter().position(|l| *l == "--settings").unwrap();
            let settings = std::fs::read_to_string(lines[at + 1]).unwrap();
            assert!(!settings.contains("disableAutoMode"), "{id}: {settings}");
        }
        host.shutdown(Duration::from_millis(200)).await;
    }

    /// 145b: a start's model reaches each agent as its own flag, before
    /// the opening prompt; one the profile refuses fails the start and the
    /// CLI never runs.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(unix)]
    async fn a_model_reaches_each_agents_argv_before_its_prompt() {
        let (host, seen, _state, roots) = synced_host(&[]).await;
        let cases = [
            ("ags_CC", "claude-code", "haiku", "--model"),
            (
                "ags_OC",
                "opencode",
                "anthropic/claude-sonnet-4-5",
                "--model",
            ),
            ("ags_CX", "codex", "gpt-5-codex", "-m"),
        ];
        for (id, provider, model, _) in cases {
            let mut start = synced_start(id, provider, None);
            if let Command::Start {
                model: m, context, ..
            } = &mut start
            {
                *m = Some(model.into());
                *context = true;
            }
            host.clone().handle(start).await;
        }
        for (id, provider, model, flag) in cases {
            wait_for("the CLI's args", || {
                recorded(roots.path(), "args", id)
                    .is_some_and(|a| a.contains(crate::mcp::OPENING_PROMPT))
            })
            .await;
            let args = recorded(roots.path(), "args", id).unwrap();
            let lines: Vec<&str> = args.lines().collect();
            let at = lines
                .iter()
                .position(|l| *l == flag)
                .unwrap_or_else(|| panic!("{provider}: {args}"));
            assert_eq!(lines[at + 1], model, "{provider}");
            let prompt = lines
                .iter()
                .position(|l| *l == crate::mcp::OPENING_PROMPT)
                .unwrap();
            assert!(at < prompt, "{provider}: the flag precedes the prompt");
        }
        let mut bad = synced_start("ags_BAD", "claude-code", None);
        if let Command::Start { model, .. } = &mut bad {
            *model = Some("--dangerously-skip-permissions".into());
        }
        host.clone().handle(bad).await;
        assert!(host.session("ags_BAD").is_none());
        assert!(start_failed(&seen, "ags_BAD"));
        assert_eq!(recorded(roots.path(), "args", "ags_BAD"), None);
        host.shutdown(Duration::from_millis(200)).await;
    }

    /// 137-2: the inventory names each workspace's canonical directory.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(unix)]
    async fn the_inventory_names_each_workspaces_directory() {
        let (host, _seen, _state, roots) = synced_host(&[]).await;
        let caps = host.capabilities();
        let names = caps["workspaces"].as_array().unwrap();
        assert!(!names.is_empty());
        for name in names {
            let name = name.as_str().unwrap();
            let real = roots.path().join(name).canonicalize().unwrap();
            assert_eq!(caps["workspace_paths"][name], real.display().to_string());
        }
        assert_eq!(
            caps["workspace_paths"].as_object().unwrap().len(),
            names.len()
        );
        host.shutdown(Duration::from_millis(200)).await;
    }

    /// AC-TS11, AC-TS17: a synced start that cannot get its token, names a
    /// kind or provider it cannot sync, or cannot write its pins, fails and
    /// never spawns the CLI on the host's own login.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(unix)]
    async fn a_synced_start_fails_closed() {
        use crate::credential::KIND;
        for (status, code) in [
            (403, "host_not_in_scope"),
            (404, "no_credential"),
            (409, "session_not_starting"),
            (503, "unavailable"),
        ] {
            let body = serde_json::json!({ "error": code }).to_string();
            let (host, seen, state, roots) = synced_host(&[(status, body)]).await;
            host.clone()
                .handle(synced_start("ags_FAIL", "claude-code", Some(KIND)))
                .await;
            assert!(host.session("ags_FAIL").is_none(), "{code}");
            assert!(start_failed(&seen, "ags_FAIL"), "{code}");
            assert_eq!(
                recorded(roots.path(), "env", "ags_FAIL"),
                None,
                "{code}: spawned"
            );
            assert!(!crate::mcp::session_dir(state.path(), "ags_FAIL").exists());
            host.shutdown(Duration::from_millis(200)).await;
        }

        let (host, seen, state, roots) = synced_host(&[(
            200,
            crate::credential::tests::ok_body(crate::credential::tests::CANARY),
        )])
        .await;
        for (session, provider, kind) in [
            ("ags_KIND", "claude-code", "openai_token"),
            ("ags_PROV", "opencode", KIND),
        ] {
            host.clone()
                .handle(synced_start(session, provider, Some(kind)))
                .await;
            assert!(host.session(session).is_none(), "{session}");
            assert!(start_failed(&seen, session), "{session}");
            assert_eq!(recorded(roots.path(), "env", session), None, "{session}");
        }
        assert!(
            !seen.lock().unwrap().iter().any(|(m, ..)| m == "GET"),
            "nothing is pulled for a launch that cannot use it"
        );

        // The settings file cannot be written: fatal when synced; a launch
        // that is not synced still runs, whatever its mode (151 N5).
        for session in ["ags_SETS", "ags_SETN", "ags_SETD"] {
            std::fs::create_dir_all(
                crate::mcp::session_dir(state.path(), session).join("claude-settings.json"),
            )
            .unwrap();
        }
        host.clone()
            .handle(synced_start("ags_SETS", "claude-code", Some(KIND)))
            .await;
        assert!(host.session("ags_SETS").is_none());
        assert!(start_failed(&seen, "ags_SETS"));
        assert_eq!(recorded(roots.path(), "env", "ags_SETS"), None);
        let mut auto = synced_start("ags_SETN", "claude-code", None);
        if let Command::Start {
            permission_mode, ..
        } = &mut auto
        {
            *permission_mode = Some("auto".into());
        }
        host.clone().handle(auto).await;
        assert!(
            host.session("ags_SETN").is_some(),
            "unsynced auto still runs"
        );
        host.clone()
            .handle(synced_start("ags_SETD", "claude-code", None))
            .await;
        assert!(
            host.session("ags_SETD").is_some(),
            "unsynced default still runs"
        );
        host.shutdown(Duration::from_millis(200)).await;
    }

    #[test]
    fn sse_events_split_at_blank_lines_and_keepalives_carry_no_data() {
        let buf = b": keepalive\n\ndata: {\"a\":1}\n\ndata: partial";
        let (first, rest) = split_event(buf).unwrap();
        assert_eq!(event_data(&first), None);
        let (second, rest) = split_event(&rest).unwrap();
        assert_eq!(event_data(&second).as_deref(), Some("{\"a\":1}"));
        assert!(split_event(&rest).is_none(), "an incomplete event waits");
        let (crlf, _) = split_event(b"data: x\r\n\r\n").unwrap();
        assert_eq!(event_data(&crlf).as_deref(), Some("x"));
    }

    #[test]
    fn commands_parse_from_the_wire() {
        let env: Envelope = serde_json::from_str(
            r#"{"cmd_seq":3,"type":"start","session":"ags_X","workspace":"w","provider":"fake","interaction":"terminal","terminal":{"cols":80,"rows":24}}"#,
        )
        .unwrap();
        assert_eq!(env.cmd_seq, 3);
        assert!(matches!(env.command, Command::Start { context: false, .. }));
        let env: Envelope = serde_json::from_str(
            r#"{"cmd_seq":3,"type":"start","session":"ags_X","workspace":"w","provider":"claude-code","terminal":{"cols":80,"rows":24},"context":true}"#,
        )
        .unwrap();
        assert!(matches!(env.command, Command::Start { context: true, .. }));
        assert!(matches!(
            env.command,
            Command::Start {
                provider_credential: None,
                credentials: None,
                ..
            }
        ));
        let env: Envelope = serde_json::from_str(
            r#"{"cmd_seq":3,"type":"start","session":"ags_X","workspace":"w","provider":"claude-code","terminal":{"cols":80,"rows":24},"provider_credential":"claude_subscription_token"}"#,
        )
        .unwrap();
        let Command::Start {
            provider_credential,
            ..
        } = &env.command
        else {
            panic!("a start");
        };
        assert_eq!(
            provider_credential.as_deref(),
            Some("claude_subscription_token")
        );
        assert!(!format!("{:?}", env.command).contains("sk-ant-"));
        let env: Envelope = serde_json::from_str(
            r#"{"cmd_seq":4,"type":"terminal.input","session":"s","data":"aGk="}"#,
        )
        .unwrap();
        assert!(matches!(env.command, Command::Input { .. }));
        let env: Envelope = serde_json::from_str(r#"{"cmd_seq":5,"type":"refresh"}"#).unwrap();
        assert!(matches!(env.command, Command::Refresh));
    }

    /// Decision 131a: the first `running` report carries what the session
    /// skipped; a session with nothing to report sends the plain one.
    #[test]
    fn the_running_report_carries_the_start_report() {
        assert_eq!(
            running_report(&serde_json::Value::Null),
            json!({"status": "running"})
        );
        let extra = json!({"mcp_skipped": [{"name": "slack"}], "mcp_plugin_local": []});
        let body = running_report(&extra);
        assert_eq!(body["status"], "running");
        assert_eq!(body["mcp_skipped"][0]["name"], "slack");
        assert_eq!(body["mcp_plugin_local"], json!([]));
    }

    #[test]
    fn an_ending_has_one_wire_form() {
        assert_eq!(status_json(None)["status"], "running");
        let v = status_json(Some(SessionEnd::Failed(EndReason::Signal(9))));
        assert_eq!(
            (
                v["status"].as_str(),
                v["end_reason"].as_str(),
                v["signal"].as_i64()
            ),
            (Some("failed"), Some("signal"), Some(9))
        );
        let v = status_json(Some(SessionEnd::Completed { exit_code: Some(2) }));
        assert_eq!(v["exit_code"], 2);
    }

    // ---- decisions 144b, 145c, 144c/145d, 145e on the host ------------------

    /// Every list on for Claude Code, as once each gate has passed.
    #[cfg(target_os = "linux")]
    const ALL_GATES: crate::harness::Gates = crate::harness::Gates {
        permission_prompt: &["claude-code"],
        signals: &[
            crate::harness::GatedSignal {
                provider: "claude-code",
                signal: "idle",
                source: "provider_hook",
            },
            crate::harness::GatedSignal {
                provider: "claude-code",
                signal: "usage_limit",
                source: "provider_hook",
            },
        ],
        results: &[crate::harness::ResultSource {
            provider: "claude-code",
            source: "provider_hook",
        }],
        denials: &["claude-code"],
        said: &["claude-code"],
        wakes: &[crate::harness::GatedWake {
            provider: "claude-code",
            mechanism: "async_rewake",
            kind: "message",
        }],
    };

    /// A spawned child on an isolated host running `script`, with its own
    /// scratch workspace, its hooks under `gates`.
    #[cfg(target_os = "linux")]
    async fn spawned_child(
        script: &str,
        gates: crate::harness::Gates,
    ) -> (
        Arc<Host>,
        Arc<Mutex<Vec<(String, serde_json::Value)>>>,
        crate::isolation::fake::FakeHelper,
        tempfile::TempDir,
        tempfile::TempDir,
        tempfile::TempDir,
    ) {
        let (host, seen, helper, state, roots) = isolated_script_host(script, None).await;
        *host.gates.lock().unwrap() = gates;
        let children = tempfile::tempdir().unwrap();
        helper.seen.lock().unwrap().children_root = Some(children.path().to_path_buf());
        host.clone().handle(spawned_start()).await;
        wait_for("the child started", || host.session("ags_CHILD").is_some()).await;
        (host, seen, helper, state, roots, children)
    }

    #[cfg(target_os = "linux")]
    fn child_posts(
        seen: &Mutex<Vec<(String, serde_json::Value)>>,
        tail: &str,
    ) -> Vec<serde_json::Value> {
        seen.lock()
            .unwrap()
            .iter()
            .filter(|(p, _)| p.ends_with(&format!("/sessions/ags_child/{tail}")))
            .map(|(_, b)| b.clone())
            .collect()
    }

    /// A-144-10 at the host: a gated agent's hooks are reported as
    /// `provider_hook` evidence (its turn as `activity`, a usage limit as
    /// `attention`), and a child's final message goes to the server with
    /// the tokens its agent counted, as does a denial (148b); the same hooks
    /// with no gate passed report nothing, and its settings gain nothing.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(target_os = "linux")]
    async fn a_144_10_a_gated_childs_hooks_are_evidence_and_an_ungated_ones_nothing() {
        let marker = "99999999-9999-4999-8999-999999999999";
        let script = format!(
            "while [ ! -e go ]; do sleep 0.05; done; {}; {}; {}; {}; {}; {}; cat more.jsonl >> t.jsonl; {}; {}; {}; exec sleep 1000",
            probe("signal working", false),
            probe("signal idle", false),
            probe("signal usage_limit", false),
            probe("result the answer is 42", false),
            probe("deny curl example.com", false),
            probe("transcript t.jsonl", false),
            probe("transcript t.jsonl", false),
            probe("say from the plugin", false),
            probe(&format!("send {marker}"), false),
        );
        let entry = |text: &str| {
            json!({"type": "assistant", "message": {"content": [{"type": "text", "text": text}]}})
                .to_string()
                + "\n"
        };
        for gated in [true, false] {
            let gates = if gated {
                ALL_GATES
            } else {
                crate::harness::Gates {
                    permission_prompt: &[],
                    signals: &[],
                    results: &[],
                    wakes: &[],
                    denials: &[],
                    said: &[],
                }
            };
            let (host, seen, _helper, state, _roots, children) =
                spawned_child(&script, gates).await;
            let ws = children.path().join("ags_CHILD/workspace");
            std::fs::write(ws.join("t.jsonl"), entry("first words")).unwrap();
            std::fs::write(ws.join("more.jsonl"), entry("second words")).unwrap();
            let settings = std::fs::read_to_string(
                crate::mcp::session_dir(state.path(), "ags_CHILD").join("claude-settings.json"),
            )
            .unwrap();
            assert_eq!(settings.contains("asyncRewake"), gated, "{settings}");
            assert_eq!(settings.contains("harness-result"), gated, "{settings}");
            assert_eq!(settings.contains("harness-denied"), gated, "{settings}");
            assert_eq!(settings.contains("harness-said"), gated, "{settings}");
            std::fs::write(ws.join("go"), "").unwrap();
            wait_for("the marker", || {
                child_posts(&seen, "status")
                    .iter()
                    .any(|b| b["harness_session"] == marker)
            })
            .await;
            if gated {
                wait_for("the hooks' evidence", || {
                    child_posts(&seen, "status").iter().any(|b| {
                        b["activity"] == "idle"
                            && b["activity_source"] == "provider_hook"
                            && b["attention"] == "usage_limit"
                    })
                })
                .await;
                wait_for("the final message", || {
                    !child_posts(&seen, "final-message").is_empty()
                })
                .await;
                assert_eq!(
                    child_posts(&seen, "final-message"),
                    [
                        json!({"text": "the answer is 42", "source": "provider_hook",
                        "usage": {"input_tokens": 12, "output_tokens": 3}})
                    ]
                );
                wait_for("the denial", || !child_posts(&seen, "denied").is_empty()).await;
                assert_eq!(
                    child_posts(&seen, "denied"),
                    [
                        json!({"tool": "Bash", "detail": "curl example.com", "source": "provider_hook"})
                    ]
                );
                wait_for("the words", || child_posts(&seen, "said").len() == 3).await;
                let said = |t: &str| json!({"messages": [{"text": t}], "source": "provider_hook"});
                assert_eq!(
                    child_posts(&seen, "said"),
                    [
                        said("first words"),
                        said("second words"),
                        said("from the plugin")
                    ],
                    "each word once: the host kept where the last read stopped"
                );
            } else {
                tokio::time::sleep(Duration::from_millis(500)).await;
                let posts = child_posts(&seen, "status");
                assert!(
                    posts
                        .iter()
                        .all(|b| b.get("activity_source").is_none() && b.get("attention").is_none()),
                    "{posts:?}"
                );
                assert!(child_posts(&seen, "final-message").is_empty());
                assert!(child_posts(&seen, "denied").is_empty());
                assert!(child_posts(&seen, "said").is_empty());
            }
            host.shutdown(Duration::from_millis(200)).await;
        }
    }

    /// A-146-1 and 146c at the host: the vectors' child start (Claude Code,
    /// reading Storm, no mode named) passes no permission flag (151 N5) and
    /// allows only its own Storm tools in its `--settings`, never the delete
    /// tools (149d), with, under the compiled lists, the permission prompt's
    /// hooks and the denial hooks.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(target_os = "linux")]
    async fn a_146_a_childs_settings_allow_its_storm_tools_and_report_its_prompt() {
        let (host, _seen, helper, state, _roots, _children) =
            spawned_child("exec sleep 1000", crate::harness::Gates::COMPILED).await;
        let settings: serde_json::Value = serde_json::from_slice(
            &std::fs::read(
                crate::mcp::session_dir(state.path(), "ags_CHILD").join("claude-settings.json"),
            )
            .unwrap(),
        )
        .unwrap();
        let rules: Vec<String> = crate::mcp::CHILD_ALLOWED_TOOLS
            .iter()
            .chain(crate::mcp::NOTIFY_ALLOWED_TOOLS.iter())
            .map(|t| format!("mcp__storm__{t}"))
            .collect();
        assert_eq!(settings["permissions"], json!({ "allow": rules }));
        for hook in ["PermissionRequest", "PostToolBatch", "PermissionDenied"] {
            assert!(settings["hooks"][hook].is_array(), "{hook}: {settings}");
        }
        let launch = helper.seen.lock().unwrap().launches[0].clone();
        let args: Vec<&str> = launch["args"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|a| a.as_str())
            .collect();
        assert!(!args.contains(&"--permission-mode"), "{args:?}");
        assert!(host.session("ags_CHILD").unwrap().events.attention_hooks);
        host.shutdown(Duration::from_millis(200)).await;
    }

    /// 151 N5 (Q-P1): an isolated (sandbox) child's mode is its parent's,
    /// passed through as the agent's own flag like any session's.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(target_os = "linux")]
    async fn an_isolated_childs_mode_is_passed_through() {
        let (host, _seen, helper, _state, _roots) =
            isolated_script_host("exec sleep 1000", None).await;
        let children = tempfile::tempdir().unwrap();
        helper.seen.lock().unwrap().children_root = Some(children.path().to_path_buf());
        let mut start = spawned_start();
        if let Command::Start {
            permission_mode, ..
        } = &mut start
        {
            *permission_mode = Some("bypass".into());
        }
        host.clone().handle(start).await;
        wait_for("the child started", || host.session("ags_CHILD").is_some()).await;
        let launch = helper.seen.lock().unwrap().launches[0].clone();
        let args: Vec<&str> = launch["args"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|a| a.as_str())
            .collect();
        assert!(
            args.windows(2)
                .any(|w| w == ["--permission-mode", "bypassPermissions"]),
            "{args:?}"
        );
        assert!(!args.contains(&"dontAsk"), "{args:?}");
        host.shutdown(Duration::from_millis(200)).await;
    }

    /// A-144-11 at the host: a hook's signal, result or waker with the
    /// session's own handle is taken only on its own socket (136i), and
    /// changes nothing otherwise; refused, it is audited.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(target_os = "linux")]
    async fn a_144_11_a_hook_is_taken_only_on_its_sessions_own_socket() {
        let (host, seen, _helper, state, _roots) =
            isolated_script_host("exec sleep 1000", None).await;
        *host.gates.lock().unwrap() = ALL_GATES;
        for id in ["ags_SA", "ags_SB"] {
            host.clone()
                .handle(harness_start(id, "claude-code", None, false))
                .await;
            wait_for("started", || host.session(id).is_some()).await;
        }
        let a = handle_of(&host, "ags_SA");
        let other = state
            .path()
            .join("sessions")
            .join("ags_SB")
            .join("mcp.sock");
        let shared = crate::mcp::socket_path(state.path());
        for socket in [other, shared] {
            let handle = a.clone();
            tokio::task::spawn_blocking(move || {
                let _ = crate::harness::send_line(
                    &socket,
                    &crate::harness::SignalLine {
                        handle: handle.clone(),
                        signal: "usage_limit".into(),
                    },
                );
                let _ = crate::harness::send_line(
                    &socket,
                    &crate::harness::ResultLine {
                        handle: handle.clone(),
                        final_message: "forged".into(),
                        usage: None,
                    },
                );
                let mut line = serde_json::to_vec(&crate::harness::WakeLine {
                    handle,
                    wake: "Stop".into(),
                })
                .unwrap();
                line.push(b'\n');
                if let Ok(mut stream) = crate::platform::ipc::connect_blocking(socket.as_os_str()) {
                    use std::io::Write;
                    let _ = stream.write_all(&line);
                    assert!(stream.read_line(4096).is_err(), "no answer, only the end");
                }
            })
            .await
            .unwrap();
        }
        wait_for("the refusals", || refusals(&host, "ags_SA").len() == 6).await;
        assert!(
            refusals(&host, "ags_SA")
                .iter()
                .all(|r| *r == ("harness", "wrong_socket")),
            "{:?}",
            refusals(&host, "ags_SA")
        );
        let s = host.session("ags_SA").unwrap();
        assert!(!*s.events.usage_limit.lock().unwrap(), "nothing changed");
        assert_eq!(*s.events.waiter.borrow(), 0, "no waiter armed");
        assert!(
            !seen
                .lock()
                .unwrap()
                .iter()
                .any(|(p, _)| p.ends_with("/final-message")),
            "nothing reached the server"
        );
        host.shutdown(Duration::from_millis(200)).await;
    }

    /// 144c, 145d: one waiter per session; Storm's mark wakes the agent once,
    /// with the kind only; a mark already woken, or 0, wakes nothing; the
    /// session's end releases its waiter. No byte is written to its
    /// terminal on the way.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(target_os = "linux")]
    async fn a_144_w_one_waiter_per_session_is_woken_once_per_mark() {
        let out = tempfile::tempdir().unwrap();
        let o = out.path().display();
        let wait = |f: &str| format!("while [ ! -e {f} ]; do sleep 0.05; done");
        let script = format!(
            "{}; {} & {}; {} & {}; {} & {}; {} & exec sleep 1000",
            wait("go1"),
            probe(&format!("wake {o}/w1"), false),
            wait("go2"),
            probe(&format!("wake {o}/w2"), false),
            wait("go3"),
            probe(&format!("wake {o}/w3"), false),
            wait("go4"),
            probe(&format!("wake {o}/w4"), false),
        );
        let (host, _seen, _helper, _state, _roots, children) =
            spawned_child(&script, ALL_GATES).await;
        let s = host.session("ags_CHILD").unwrap();
        let go = |f: &str| {
            std::fs::write(children.path().join("ags_CHILD/workspace").join(f), "").unwrap()
        };
        let read = |f: &str| -> serde_json::Value {
            serde_json::from_str(&std::fs::read_to_string(out.path().join(f)).unwrap()).unwrap()
        };
        let armed = |n: u64| *s.events.waiter.borrow() >= n;
        let output_before = s.events.ring.lock().unwrap().end();
        let wake = |kind: &str, mark: i64| Command::Wake {
            session: "ags_CHILD".into(),
            kind: kind.into(),
            mark,
        };

        go("go1");
        wait_for("the first waiter", || armed(1)).await;
        go("go2");
        wait_for("the first waiter released", || {
            out.path().join("w1").exists()
        })
        .await;
        assert_eq!(
            read("w1"),
            json!({"release": true}),
            "one waiter per session"
        );
        host.clone().handle(wake("events", 3)).await;
        wait_for("the wake", || out.path().join("w2").exists()).await;
        assert_eq!(read("w2"), json!({"wake": "events"}));

        go("go3");
        wait_for("the third waiter", || armed(3)).await;
        host.clone().handle(wake("events", 3)).await;
        host.clone().handle(wake("events", 0)).await;
        host.clone().handle(wake("bogus", 9)).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!out.path().join("w3").exists(), "a mark is woken once");
        host.clone().handle(wake("message", 4)).await;
        wait_for("the next mark", || out.path().join("w3").exists()).await;
        assert_eq!(read("w3"), json!({"wake": "message"}));

        go("go4");
        wait_for("the fourth waiter", || armed(4)).await;
        // The session ending (its processes, the waker among them, go with
        // its unit; here the waker is left to hear it).
        s.events.gone.send_replace(true);
        wait_for("its release at the end", || out.path().join("w4").exists()).await;
        assert_eq!(read("w4"), json!({"release": true}));
        assert_eq!(
            s.events.ring.lock().unwrap().end(),
            output_before,
            "the agent's terminal saw nothing of it"
        );
        host.shutdown(Duration::from_millis(200)).await;
    }

    /// 145e: `park` stops a child as an end does, its helper keeps its
    /// workspace for a resume, and it is reported `parked`; an `end` is
    /// still an end.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(target_os = "linux")]
    async fn a_145_8_park_stops_a_child_and_its_helper_keeps_it_for_a_resume() {
        for park in [true, false] {
            let (host, seen, helper, _state, _roots, _children) =
                spawned_child("exec sleep 1000", crate::harness::Gates::COMPILED).await;
            wait_for("running", || {
                child_posts(&seen, "status")
                    .iter()
                    .any(|b| b["status"] == "running")
            })
            .await;
            let command = if park {
                Command::Park {
                    session: "ags_CHILD".into(),
                }
            } else {
                Command::End {
                    session: "ags_CHILD".into(),
                }
            };
            host.clone().handle(command).await;
            wait_for("its end", || host.session("ags_CHILD").is_none()).await;
            let last = child_posts(&seen, "status").pop().unwrap();
            assert_eq!(last["status"] == "parked", park, "{last}");
            assert_eq!(
                helper.seen.lock().unwrap().parked == ["ags_CHILD"],
                park,
                "the helper keeps it"
            );
            host.shutdown(Duration::from_millis(200)).await;
        }
    }

    /// 145e: a parked child is started again in its own session, from its
    /// own kept conversation, sent to its next task; a child may resume
    /// nothing else.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(target_os = "linux")]
    async fn a_145_8_a_parked_child_resumes_only_its_own_conversation() {
        let uuid = "80d0cf8c-8176-43b4-8206-7908d74d1387";
        let out = tempfile::tempdir().unwrap();
        let script = format!(
            "printf '%s\\n' \"$@\" > {}/args; exec sleep 1000",
            out.path().display()
        );
        let resumed = |from: &str| {
            let mut start = spawned_start();
            if let Command::Start {
                resume,
                resumed_from,
                ..
            } = &mut start
            {
                *resume = Some(uuid.into());
                *resumed_from = Some(from.into());
            }
            start
        };
        let (host, seen, helper, _state, _roots) = isolated_script_host(&script, None).await;
        let children = tempfile::tempdir().unwrap();
        helper.seen.lock().unwrap().children_root = Some(children.path().to_path_buf());
        host.clone().handle(resumed("ags_OTHER")).await;
        wait_for("its refusal", || {
            child_posts(&seen, "status")
                .iter()
                .any(|b| b["status"] == "failed")
        })
        .await;
        assert!(
            host.session("ags_CHILD").is_none(),
            "not another's conversation"
        );

        let (host, _seen, helper, _state, _roots) = isolated_script_host(&script, None).await;
        helper.seen.lock().unwrap().children_root = Some(children.path().to_path_buf());
        host.clone().handle(resumed("ags_CHILD")).await;
        wait_for("its arguments", || out.path().join("args").exists()).await;
        let args: Vec<String> = std::fs::read_to_string(out.path().join("args"))
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        let at = args.iter().position(|a| a == "--resume").unwrap();
        assert_eq!(args[at + 1], uuid);
        assert_eq!(
            args.last().map(String::as_str),
            Some(crate::harness::WAKE_MESSAGE_TEXT),
            "sent to its next task"
        );
        let launch = helper
            .seen
            .lock()
            .unwrap()
            .launches
            .last()
            .cloned()
            .unwrap();
        assert_eq!(
            launch["resume"],
            json!({"from": "ags_CHILD", "conversation": uuid}),
            "its own kept conversation"
        );
        host.shutdown(Duration::from_millis(200)).await;
    }

    /// Decision 155: a host whose `shell` runs `script`, on the recording
    /// server, with `extra` in its `runtime.toml`.
    #[cfg(target_os = "linux")]
    async fn prober_host(
        script: &str,
        extra: &str,
    ) -> (
        Arc<Host>,
        Arc<Mutex<Vec<(String, serde_json::Value)>>>,
        tempfile::TempDir,
        tempfile::TempDir,
    ) {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let (url, seen) = recording_server().await;
        let state = tempfile::tempdir().unwrap();
        let roots = tempfile::tempdir().unwrap();
        std::fs::create_dir(roots.path().join("w")).unwrap();
        let key = HostKey::generate();
        key.save(state.path()).unwrap();
        HostConfig {
            server_url: url,
            server_id: "srv_TEST".into(),
            server_pubkey: HostKey::generate().public_key_b64(),
            host_id: "hst_TEST".into(),
            key_id: key.key_id.clone(),
        }
        .save(state.path())
        .unwrap();
        let script = script.replace("$W", &roots.path().join("w").display().to_string());
        let config: RuntimeConfig = toml::from_str(&format!(
            "workspace_roots = [{:?}]\n{extra}\n[[providers]]\nid = \"shell\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", {script:?}]\n",
            roots.path().display().to_string(),
        ))
        .unwrap();
        let host = Host::new(state.path(), config).unwrap();
        *host.token.write().await = Some("sht_test".into());
        host.link_up.send_replace(true);
        (host, seen, state, roots)
    }

    /// Claude Code's startup queries as S0 captured them, then everything the
    /// program is sent, raw, in `$W/<session>.in`; two more probes later.
    #[cfg(target_os = "linux")]
    const PROBER: &str = r#"stty raw -echo
        printf '\033]0;\342\234\263 Claude Code\007\033[>0q\033[?u\033]7501;?\007\033[c'
        (sleep 0.8; printf '\033]7501;?\007\033[c'; sleep 0.4; printf '\033]7501;?\033\\:again') &
        exec cat > "$W/$STORM_RUNTIME_SESSION.in""#;

    #[cfg(target_os = "linux")]
    const DA1_REPLY: &[u8] = b"\x1b[?62;22c";

    /// What `PROBER` was sent once its later probes went out.
    #[cfg(target_os = "linux")]
    async fn prober_input(host: &Arc<Host>, roots: &tempfile::TempDir, id: &str) -> Vec<u8> {
        let input = roots.path().join(format!("w/{id}.in"));
        eventually("the program's later probes", || {
            output(host, id).contains(":again")
        })
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        std::fs::read(input).unwrap()
    }

    /// AM112, A-155-1, A-155-2: the host's reply reaches the program before
    /// the DA1 reply a client sends on seeing the probe, and it is the only
    /// one for the process across a resize, a replay and later probes.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(target_os = "linux")]
    async fn the_probe_is_answered_once_and_before_the_clients_da1() {
        let (host, seen, _state, roots) = prober_host(PROBER, "").await;
        host.clone().handle(start("ags_PROBE", "shell")).await;
        eventually("the probe in the output", || {
            output(&host, "ags_PROBE").contains("7501;?")
        })
        .await;
        let shown = std::time::Instant::now();
        host.clone()
            .handle(Command::Input {
                session: "ags_PROBE".into(),
                data: BASE64.encode(DA1_REPLY),
            })
            .await;
        let input = roots.path().join("w/ags_PROBE.in");
        eventually("the reply reached the program", || {
            std::fs::read(&input).is_ok_and(|b| b.starts_with(crate::program_status::PROBE_REPLY))
        })
        .await;
        assert!(
            shown.elapsed() < Duration::from_secs(1),
            "{:?}",
            shown.elapsed()
        );
        host.clone()
            .handle(Command::Resize {
                session: "ags_PROBE".into(),
                cols: 100,
                rows: 30,
            })
            .await;
        host.clone()
            .handle(Command::Replay {
                session: "ags_PROBE".into(),
                from: 0,
            })
            .await;
        let got = prober_input(&host, &roots, "ags_PROBE").await;
        assert_eq!(
            got,
            [crate::program_status::PROBE_REPLY, DA1_REPLY].concat()
        );
        let posts = seen.lock().unwrap().clone();
        let program: Vec<_> = posts
            .iter()
            .filter(|(p, b)| p.ends_with("/ags_probe/status") && b.get("program_status").is_some())
            .collect();
        assert!(
            !program.is_empty(),
            "an answered session carries program_status"
        );
        assert!(
            program.iter().all(|(_, b)| b["program_status"].is_null()),
            "no record yet"
        );
        host.shutdown(Duration::from_millis(200)).await;
    }

    /// The kill switch: no reply, no parsing, nothing new in a post, and the
    /// title still gives activity (A-155-3).
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(target_os = "linux")]
    async fn with_program_status_off_nothing_is_answered() {
        let (host, seen, _state, roots) = prober_host(PROBER, "program_status = false").await;
        host.clone().handle(start("ags_OFF", "shell")).await;
        eventually("the probe in the output", || {
            output(&host, "ags_OFF").contains("7501;?")
        })
        .await;
        host.clone()
            .handle(Command::Input {
                session: "ags_OFF".into(),
                data: BASE64.encode(DA1_REPLY),
            })
            .await;
        assert_eq!(prober_input(&host, &roots, "ags_OFF").await, DA1_REPLY);
        eventually("idle from the title", || {
            seen.lock()
                .unwrap()
                .iter()
                .any(|(p, b)| p.ends_with("/ags_off/status") && b["activity"] == "idle")
        })
        .await;
        assert!(
            seen.lock()
                .unwrap()
                .iter()
                .all(|(_, b)| b.get("program_status").is_none()
                    && b.get("activity_source").is_none())
        );
        host.shutdown(Duration::from_millis(200)).await;
    }

    /// AM113: records are posted as `program_status {state, kind, app}`,
    /// with activity and attention from them and the source
    /// `program_status`; a change is not held a second for the title
    /// limiter; `msg=` never leaves the host; `hello` carries the record.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(target_os = "linux")]
    async fn records_are_posted_at_once_without_their_messages() {
        let secret = BASE64.encode(b"approve Bash: echo SECRET-WORDS");
        let script = format!(
            r#"printf '\033]0;\342\234\263 Claude Code\007\033]7501;?\007'
            sleep 0.3; printf '\033]7501;state=idle:app=claude-code\007\033]0;Claude Code\007'
            sleep 0.3; printf '\033]7501;state=working:app=claude-code:msg={secret}\007'
            sleep 0.2; printf '\033]7501;state=blocked:app=claude-code:kind=permission:msg={secret}\007'
            exec sleep 1000"#
        );
        let (host, seen, _state, _roots) = prober_host(&script, "").await;
        host.clone().handle(start("ags_REC", "shell")).await;
        let posted = |state: &'static str| {
            let seen = seen.clone();
            move || {
                seen.lock().unwrap().iter().any(|(p, b)| {
                    p.ends_with("/ags_rec/status") && b["program_status"]["state"] == state
                })
            }
        };
        eventually("working posted", posted("working")).await;
        let working = std::time::Instant::now();
        eventually("blocked posted", posted("blocked")).await;
        assert!(
            working.elapsed() < Duration::from_millis(700),
            "blocked took {:?} after working",
            working.elapsed()
        );
        let posts = seen.lock().unwrap().clone();
        let body = |state: &str| {
            posts
                .iter()
                .find(|(p, b)| {
                    p.ends_with("/ags_rec/status") && b["program_status"]["state"] == state
                })
                .unwrap()
                .1
                .clone()
        };
        let w = body("working");
        assert_eq!(
            (
                &w["activity"],
                &w["activity_source"],
                &w["program_status"]["app"]
            ),
            (
                &json!("working"),
                &json!("program_status"),
                &json!("claude-code")
            )
        );
        assert!(w.get("attention").is_none());
        let b = body("blocked");
        assert_eq!(
            b["program_status"],
            json!({"state": "blocked", "kind": "permission", "app": "claude-code"})
        );
        assert_eq!(
            (&b["activity"], &b["attention"], &b["attention_source"]),
            (
                &json!("idle"),
                &json!("permission_prompt"),
                &json!("program_status")
            )
        );
        assert_eq!(body("idle")["activity"], "idle");
        for (_, b) in &posts {
            let text = b.to_string();
            assert!(
                !text.contains("SECRET") && !text.contains(&secret) && !text.contains("\"msg\""),
                "{text}"
            );
        }
        host.hello().await.unwrap();
        let hello = seen
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(p, _)| p.ends_with("/hello"))
            .unwrap()
            .1
            .clone();
        assert_eq!(hello["sessions"][0]["program_status"]["kind"], "permission");
        assert_eq!(hello["sessions"][0]["attention"], "permission_prompt");
        host.shutdown(Duration::from_millis(200)).await;
    }

    /// 161-R1: OSC 9/777/99 are posted as `terminal_notice`; ConEmu's
    /// `9;4` progress and OpenCode's OSC 99 probe never become one and are
    /// never answered; the bytes the client reads are exactly what the
    /// program wrote.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(target_os = "linux")]
    async fn terminal_notices_are_posted_and_the_probe_is_never_answered() {
        let script = r#"stty raw -echo
            printf 'hello '
            printf '\033]777;notify;tidier;Approve Bash?\007'
            printf '\033]9;4;0\007'
            printf '\033]99;i=opentui-notifications:p=?\007'
            printf ' world'
            exec cat > "$W/$STORM_RUNTIME_SESSION.in""#;
        let (host, seen, _state, roots) = prober_host(script, "").await;
        host.clone().handle(start("ags_NOTICE", "shell")).await;
        let expected = "hello \x1b]777;notify;tidier;Approve Bash?\x07\x1b]9;4;0\x07\x1b]99;i=opentui-notifications:p=?\x07 world";
        eventually("the full output reached the ring", || {
            output(&host, "ags_NOTICE") == expected
        })
        .await;
        eventually("the notice posted", || {
            seen.lock().unwrap().iter().any(|(p, b)| {
                p.ends_with("/ags_notice/status") && b.get("terminal_notice").is_some()
            })
        })
        .await;
        let posts = seen.lock().unwrap().clone();
        let with_notice = posts
            .iter()
            .find(|(p, b)| p.ends_with("/ags_notice/status") && b.get("terminal_notice").is_some())
            .unwrap()
            .1
            .clone();
        assert_eq!(
            with_notice["terminal_notice"],
            json!([{"seq": 1, "title": "tidier", "body": "Approve Bash?", "source_form": "osc777"}]),
            "the progress form and the probe never became a notice"
        );
        assert_eq!(
            with_notice["status"], "running",
            "a lean post: nothing else changed"
        );
        assert!(
            with_notice.get("title").is_none() && with_notice.get("activity").is_none(),
            "161-R1 fix 4: no needless title/activity resend, {with_notice}"
        );
        assert!(
            posts
                .iter()
                .filter(|(p, _)| p.ends_with("/ags_notice/status"))
                .all(|(_, b)| b["terminal_notice"].as_array().is_none_or(|a| a.len() == 1)),
            "exactly one notice, ever"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
        let input = std::fs::read(roots.path().join("w/ags_NOTICE.in")).unwrap_or_default();
        assert!(input.is_empty(), "the probe was never answered: {input:?}");
        host.shutdown(Duration::from_millis(200)).await;
    }

    /// 161-R1 fix 3: a notice queued right before the session exits still
    /// reaches the server, on the same report that ends the session.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(target_os = "linux")]
    async fn a_notice_queued_at_exit_is_posted_with_the_end_report() {
        let script = r#"stty raw -echo
            printf '\033]777;notify;tidier;Finished\007'
            exec true"#;
        let (host, seen, _state, _roots) = prober_host(script, "").await;
        host.clone().handle(start("ags_ENDNOTE", "shell")).await;
        let is_end = |b: &serde_json::Value| {
            matches!(
                b["status"].as_str(),
                Some("completed" | "failed" | "stopped")
            )
        };
        eventually("the session ended", || {
            seen.lock()
                .unwrap()
                .iter()
                .any(|(p, b)| p.ends_with("/ags_endnote/status") && is_end(b))
        })
        .await;
        let posts = seen.lock().unwrap().clone();
        let ended = posts
            .iter()
            .find(|(p, b)| p.ends_with("/ags_endnote/status") && is_end(b))
            .unwrap()
            .1
            .clone();
        assert_eq!(
            ended["terminal_notice"],
            json!([{"seq": 1, "title": "tidier", "body": "Finished", "source_form": "osc777"}]),
            "the notice reached the server before the session was removed: {ended}"
        );
        host.shutdown(Duration::from_millis(200)).await;
    }

    /// Safeguard (2): records that stop parsing make activity unknown (null),
    /// never idle; (3) three failures open the host's breaker, so the next
    /// session's probe is not answered and its title gives its activity.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(target_os = "linux")]
    async fn bad_records_make_activity_unknown_and_open_the_breaker() {
        let script = r#"if [ "$STORM_RUNTIME_SESSION" = ags_BAD ]; then
            printf '\033]7501;?\007'; sleep 0.3
            printf '\033]7501;state=working:app=claude-code\007'; sleep 0.3
            printf '\033]7501;state=thinking\007\033]7501;app=x\007\033]7501;state=bogus:id=t\007'
            exec sleep 1000
        fi
        stty raw -echo
        printf '\033]0;\342\227\220 Busy\033\\\033]7501;?\007'
        (sleep 1.2; printf ':again') &
        exec cat > "$W/$STORM_RUNTIME_SESSION.in""#;
        let (host, seen, _state, roots) = prober_host(script, "").await;
        host.clone().handle(start("ags_BAD", "shell")).await;
        eventually("unknown posted", || {
            seen.lock().unwrap().iter().any(|(p, b)| {
                p.ends_with("/ags_bad/status")
                    && b["activity"].is_null()
                    && b["activity_source"] == "program_status"
                    && b["program_status"].is_null()
            })
        })
        .await;
        eventually("the breaker opened", || !host.program_breaker.closed()).await;
        host.clone().handle(start("ags_NEXT", "shell")).await;
        assert!(
            prober_input(&host, &roots, "ags_NEXT").await.is_empty(),
            "not answered"
        );
        eventually("working from the title", || {
            seen.lock().unwrap().iter().any(|(p, b)| {
                p.ends_with("/ags_next/status")
                    && b["title"] == "Busy"
                    && b["activity"] == "working"
            })
        })
        .await;
        assert!(
            seen.lock()
                .unwrap()
                .iter()
                .filter(|(p, _)| p.contains("/ags_next/"))
                .all(|(_, b)| b.get("program_status").is_none())
        );
        host.shutdown(Duration::from_millis(200)).await;
    }

    /// Safeguard (1): the probe answered but no record comes, as when the
    /// program never took the reply: activity stays the title's.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(target_os = "linux")]
    async fn no_record_after_the_reply_keeps_title_activity() {
        let script = r#"printf '\033]7501;?\007\033]0;\342\227\220 Busy\007'
            sleep 2.5; printf '\033]0;\342\234\263 Busy\007'; exec sleep 1000"#;
        let (host, seen, _state, _roots) = prober_host(script, "").await;
        host.clone().handle(start("ags_QUIET", "shell")).await;
        for activity in ["working", "idle"] {
            eventually(activity, || {
                seen.lock().unwrap().iter().any(|(p, b)| {
                    p.ends_with("/ags_quiet/status")
                        && b["title"] == "Busy"
                        && b["activity"] == activity
                })
            })
            .await;
        }
        for (p, b) in seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(p, b)| p.ends_with("/ags_quiet/status") && b.get("title").is_some())
        {
            assert!(
                b["program_status"].is_null() && b.get("activity_source").is_none(),
                "{p} {b}"
            );
        }
        host.shutdown(Duration::from_millis(200)).await;
    }

    /// 157g: the client's answer to its program's OSC 11 query is read from
    /// its input, posted as `terminal_answered` once per change and carried
    /// by `hello`; the bytes reach the program unchanged.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(target_os = "linux")]
    async fn the_answered_brightness_is_reported_once_per_change() {
        let script = r#"stty raw -echo; exec cat > "$W/$STORM_RUNTIME_SESSION.in""#;
        let (host, seen, _state, roots) = prober_host(script, "program_status = false").await;
        host.clone().handle(start("ags_ANS", "shell")).await;
        eventually("the session runs", || {
            seen.lock()
                .unwrap()
                .iter()
                .any(|(p, b)| p.ends_with("/ags_ans/status") && b["status"] == "running")
        })
        .await;
        let answers = || -> Vec<serde_json::Value> {
            seen.lock()
                .unwrap()
                .iter()
                .filter(|(p, _)| p.ends_with("/ags_ans/status"))
                .filter_map(|(_, b)| b.get("terminal_answered").cloned())
                .collect()
        };
        let writes: [&[u8]; 5] = [
            b"hi ]11;#000000\r\x1b]11;rgb:ff",
            b"ff/ffff/ffff\x1b",
            b"\\",
            b"\x1b]11;rgb:fe/fe/fe\x07ok",
            b"\x1b]11;rgb:1e1e/1e1e/1e1e\x07",
        ];
        let send = |bytes: &[u8]| {
            host.clone().handle(Command::Input {
                session: "ags_ANS".into(),
                data: BASE64.encode(bytes),
            })
        };
        for w in &writes[..4] {
            send(w).await;
        }
        eventually("light", || answers() == [json!("light")]).await;
        send(writes[4]).await;
        eventually("dark", || answers().last() == Some(&json!("dark"))).await;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(answers(), [json!("light"), json!("dark")]);

        let input = roots.path().join("w/ags_ANS.in");
        let sent = writes.concat();
        eventually("the input reached the program", || {
            std::fs::read(&input).is_ok_and(|b| b.len() >= sent.len())
        })
        .await;
        assert_eq!(std::fs::read(&input).unwrap(), sent);

        host.hello().await.unwrap();
        let hello = seen
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(p, _)| p.ends_with("/hello"))
            .map(|(_, b)| b.clone())
            .unwrap();
        assert_eq!(hello["sessions"][0]["terminal_answered"], "dark");
        host.shutdown(Duration::from_millis(200)).await;
    }

    /// Decision 157's theme catch-up fix: the program's `CSI ? 2031 h`/`l`
    /// in its output is posted as `terminal_scheme_report` once per change
    /// and carried by `hello`, regardless of `titles`/`program_status`.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(target_os = "linux")]
    async fn the_scheme_report_mode_is_reported_once_per_change() {
        let script = r#"printf '\033[?2031h'; sleep 1.5; printf '\033[?2031l'; exec sleep 1000"#;
        let (host, seen, _state, _roots) = prober_host(script, "program_status = false").await;
        host.clone().handle(start("ags_SCR", "shell")).await;
        eventually("the session runs", || {
            seen.lock()
                .unwrap()
                .iter()
                .any(|(p, b)| p.ends_with("/ags_scr/status") && b["status"] == "running")
        })
        .await;
        let reports = || -> Vec<serde_json::Value> {
            seen.lock()
                .unwrap()
                .iter()
                .filter(|(p, _)| p.ends_with("/ags_scr/status"))
                .filter_map(|(_, b)| b.get("terminal_scheme_report").cloned())
                .collect()
        };
        eventually("on", || reports() == [json!(true)]).await;
        eventually("off", || reports().last() == Some(&json!(false))).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(reports(), [json!(true), json!(false)]);

        host.hello().await.unwrap();
        let hello = seen
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(p, _)| p.ends_with("/hello"))
            .map(|(_, b)| b.clone())
            .unwrap();
        assert_eq!(hello["sessions"][0]["terminal_scheme_report"], false);
        host.shutdown(Duration::from_millis(200)).await;
    }

    #[cfg(unix)]
    mod secret_tests {
        use super::*;
        include!("secret_tests.rs");
    }
}
