//! The Agent Manager: the control plane of the Agent Runtime (freeze §3;
//! decisions 77 and 77c).
//!
//! **This is the only session authority.** It holds identity, ownership and
//! the lifecycle record; Runtime Hosts run agents and are told nothing about
//! who owns them. Clients talk only to this server, never to a host.
//!
//! It keeps two kinds of state:
//! - **Durable:** session records in `state/agent/agent.db` ([`store`]) and
//!   the default provider in `state/agent/config.json`.
//! - **Live, in memory:** which hosts are connected, the command channel to
//!   each, what each one offers, and a bounded output cache per session
//!   ([`cache`]). All of it is rebuilt from `hello` after a restart.
//!
//! Locks here are `std::sync::Mutex` held for a few map operations and never
//! across an `.await`, so no request can wedge another the way a held
//! `auth_db` guard once did.

pub mod acts;
pub mod attention;
pub mod cache;
pub mod cascade;
pub mod changes;
pub mod credential;
pub mod deletes;
pub mod events;
pub mod images;
pub mod inbox;
pub mod jobs;
pub mod model;
pub mod notifications;
pub mod ntfy;
pub mod park;
pub mod permission;
pub mod program;
pub mod round;
pub mod said;
pub mod scope;
pub mod snapshot;
pub mod store;
pub mod typed;
pub mod wake;

#[cfg(test)]
mod acts_tests;
#[cfg(test)]
mod attention_tests;
#[cfg(test)]
mod cascade_tests;
#[cfg(test)]
mod events_tests;
#[cfg(test)]
mod inbox_tests;
#[cfg(test)]
mod lifecycle_tests;
#[cfg(test)]
mod scope_tests;
#[cfg(test)]
mod spawn_tests;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, watch};

use cache::{OutputCache, Read};
use credential::CredentialOutcome;
pub use store::{Crew, Membership, RoleLabel};
use store::{Fallback, LaunchRecord, McpGrant, SessionRecord, Store, WriteRecord};

/// The fallback order when a host lacks the requested provider (freeze §6).
pub const FALLBACK_ORDER: [&str; 3] = ["claude-code", "opencode", "shell"];

/// The adapters that may be a spawning parent (decision 134, "candidate").
pub const SPAWN_PROVIDERS: [&str; 3] = ["claude-code", "opencode", "codex"];

/// A spawn switch a person set: the session, what it was and what it is
/// now.
#[derive(Debug)]
pub struct SpawnChange {
    pub session: SessionRecord,
    pub was: bool,
    pub enabled: bool,
}

/// A session's spawn switch on its view (134-10).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SpawnView {
    pub enabled: bool,
    /// Launched with the switch on (141e): only such a session turns it on.
    pub launched_on: bool,
    /// Its children write to its write vault (151m).
    pub children_write: bool,
    /// What turning it on would be refused with now (134-2's codes); absent
    /// when it would turn on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refused: Option<&'static str>,
}
pub const DEFAULT_PROVIDER: &str = "claude-code";
/// Largest input POST (freeze §11.1).
pub const MAX_INPUT_BYTES: usize = 64 * 1024;

/// What a `start` says the session may use (decision 165): kinds, never names.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct StartCredentials {
    pub ssh: bool,
    /// The http credentials in scope, by name (decision 165-6); each gets a
    /// base URL in the session's environment. Omitted when there are none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub http: Vec<String>,
}

/// The names of a session's (id, then its host's) http credentials in scope
/// (decision 165-6).
pub type HttpScope = std::sync::Arc<dyn Fn(&str, &str) -> Vec<String> + Send + Sync>;

/// Most names a `start` lists: each is an environment variable.
pub const MAX_HTTP_NAMES: usize = 64;

/// Whether a session (its id, then its host's) has an ssh credential in
/// scope, by the same rule signing applies (decision 165-3).
pub type SshScope = std::sync::Arc<dyn Fn(&str, &str) -> bool + Send + Sync>;

/// A command to a host, sent down its link (freeze §11.5).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "type")]
// One lives per message, briefly: boxing `Start` would buy nothing.
#[allow(clippy::large_enum_variant)]
pub enum Command {
    #[serde(rename = "start")]
    Start {
        session: String,
        workspace: String,
        provider: String,
        interaction: String,
        terminal: TerminalSize,
        /// The connections this session may use (AM23, spec §6): ids and
        /// slugs only. Omitted when empty, so a session without grants sends
        /// exactly the bytes it always did — an old host ignores the field
        /// anyway, which is why a launch never relies on it (§6, old hosts).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        mcp: Vec<McpGrant>,
        /// The session was started from a note or with a role (decision
        /// 138f): the runtime adds its fixed opening prompt. A flag, never
        /// text, so no note data reaches argv.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        context: bool,
        /// The agent's own session to reopen (decision 89). Omitted on a
        /// fresh launch, so its bytes are unchanged.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resume: Option<String>,
        /// Token sync (decision 124): the host must pull this credential for
        /// the session before starting it, and fail the start if it cannot.
        /// A kind, never a value. Omitted when nothing is delivered, so the
        /// bytes are unchanged for every other launch.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_credential: Option<String>,
        /// The model the agent starts on (decision 145b), checked for its
        /// agent; the host's profile checks it again and passes it as the
        /// agent's own flag. Omitted when none is chosen.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// The permission mode the person chose (decision 146b), checked for
        /// the agent; the host maps it to the agent's own flag or config.
        /// Omitted for `default`, so every other start's bytes are unchanged.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        permission_mode: Option<String>,
        /// A session launched with the spawn switch on (146a): its host
        /// pre-allows the spawn tools in the agent's own config. Omitted
        /// otherwise.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        spawn: bool,
        /// A resume's predecessor (decision 136e): an isolated host copies
        /// the conversation from that session's kept files, never from
        /// another's. Omitted on a fresh launch; an old host ignores it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resumed_from: Option<String>,
        /// A spawned child's parent (134-5): the host makes the child's own
        /// workspace from `workspace`, the parent's, before it starts it
        /// (137-1). Omitted for every other start.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        child_of: Option<String>,
        /// Where a child on a host without child workspaces starts, or a
        /// resume of one that did (151 N6): an absolute directory the host
        /// checks is canonical and inside one of its roots. Omitted
        /// otherwise, so the session starts in `workspace`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        /// A Shell's typed-in line (153-S3): written to its terminal once it
        /// is ready, without Enter. Data for the PTY, never argv or the
        /// environment. Sent only to a host that says `typed_input`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        typed_input: Option<String>,
        /// How the client draws the terminal, `light` or `dark` (decision
        /// 157, 171-8): the host sets `COLORFGBG` from it. Omitted when the
        /// launch said nothing, so every other start's bytes are unchanged;
        /// an old host ignores it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        terminal_brightness: Option<TerminalBrightness>,
        /// The credentials the session has in scope on a host that can use
        /// them (decision 165): the host sets up what it needs, such as the
        /// session's ssh-agent. Omitted when there are none, so every other
        /// start's bytes are unchanged; an old host ignores it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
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
    /// An **unsolicited** upstream message for a session's bridge (spec §9:
    /// `list_changed`, a resource update). At most once: lost if the link is
    /// down. Request-scoped messages never come this way — they ride their
    /// call's own response stream.
    #[serde(rename = "mcp.message")]
    McpMessage {
        session: String,
        connection: String,
        message: serde_json::Value,
    },
    /// An image to pull and stage for a paste (D15 AM46). The bytes are not
    /// here: the host fetches them.
    #[serde(rename = "terminal.image")]
    TerminalImage {
        session: String,
        image: String,
        size: u64,
        blake3: String,
        ext: String,
    },
    /// Install, update or remove an agent CLI (decision 133). The host
    /// reports on `/v1/runtime/agents/jobs/{job}`.
    #[serde(rename = "agent.install")]
    AgentInstall {
        job: String,
        agent: String,
        op: String,
    },
    /// A person's look at, Apply of or delete of a child's workspace
    /// (decision 137e, 137g). The host carries it to its isolation helper,
    /// which checks every field, and answers on
    /// `/v1/runtime/children/{request}`.
    #[serde(rename = "child.workspace")]
    ChildWorkspace {
        request: String,
        op: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        child: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<String>,
    },
    /// A person's new workspace (decision 141c): a folder under the host's
    /// first workspace root, a git repository if `git`. The host answers on
    /// `/v1/runtime/workspaces/{request}`.
    #[serde(rename = "workspace.create")]
    WorkspaceCreate {
        request: String,
        name: String,
        git: bool,
    },
    /// 145e: stop a child whose round is done, keeping its conversation
    /// and its workspace for the message that resumes it. The host stops it
    /// as an `end` does and reports it `parked`.
    #[serde(rename = "park")]
    Park { session: String },
    /// 144c, 145d: the session has something unread, up to `mark`: events
    /// (a parent, `kind: "events"`) or a message (a child, `"message"`). A
    /// mark of 0 is nothing unread. Codes and a number only, never content;
    /// the host's waker turns it into the agent's documented wake. Sent only
    /// for an agent on `events::WAKE`.
    #[serde(rename = "wake")]
    Wake {
        session: String,
        kind: String,
        mark: i64,
    },
    /// Decision 162-2: ask a host for its live diagnostics bundle. The host
    /// answers once, posting `request_id` and its `Diag` to
    /// `/v1/runtime/diag`. Sent only to a host that says `diag` — an old
    /// host is never asked, and its gather result is `no_reply`.
    #[serde(rename = "diag")]
    Diag { request_id: String },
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
            | Self::Park { session }
            | Self::Wake { session, .. }
            | Self::Input { session, .. }
            | Self::Resize { session, .. }
            | Self::Replay { session, .. }
            | Self::McpMessage { session, .. }
            | Self::TerminalImage { session, .. } => Some(session),
            Self::Refresh
            | Self::AgentInstall { .. }
            | Self::ChildWorkspace { .. }
            | Self::WorkspaceCreate { .. }
            | Self::Diag { .. } => None,
        }
    }
}

/// A command with its sequence number, as it goes on the wire.
#[derive(Debug, Clone, Serialize)]
pub struct Envelope {
    pub cmd_seq: u64,
    #[serde(flatten)]
    pub command: Command,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct TerminalSize {
    pub cols: u16,
    pub rows: u16,
}

/// What a host offers (freeze §5.5). No resource metrics.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Capabilities {
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub providers: Vec<ProviderCap>,
    #[serde(default)]
    pub workspaces: Vec<String>,
    /// The folders the host finds workspaces in. An old host does not say.
    #[serde(default)]
    pub workspace_roots: Vec<String>,
    #[serde(default)]
    pub max_sessions: u32,
    /// The host runs `storm-runtime mcp-bridge` (spec §6). A host that does
    /// not say so is an old host: its sessions get no grants, and the launch
    /// says why.
    #[serde(default)]
    pub mcp_bridge: bool,
    /// The host posts `/v1/runtime/heartbeat` while its link is up (B-1), so
    /// a link it has gone silent on can be dropped. An old host does not, and
    /// its link is never dropped for silence.
    #[serde(default)]
    pub heartbeat: bool,
    /// The host stages pasted images (`terminal.image`, 85e). An old host
    /// does not: a paste to it is refused at once instead of timing out.
    #[serde(default)]
    pub images: bool,
    /// The providers whose conversations the host can resume (decision 89).
    /// An old host says nothing and is never sent a resume: it would start a
    /// new conversation under the old one's name.
    #[serde(default)]
    pub resume: Vec<String>,
    /// The provider credential kinds the host can pull (decision 124). An old
    /// host says nothing and is never told to pull.
    #[serde(default)]
    pub provider_credentials: Vec<String>,
    /// The credential kinds (`ssh`, `secret`, `http`) the host can use for a
    /// session (decision 165). An old host says nothing: none is available.
    #[serde(default)]
    pub credentials: Vec<String>,
    /// The remote servers the host's agents' plugins declare (decision
    /// 131g), for the owner's suggestions. An old host says nothing.
    #[serde(default)]
    pub plugin_mcp_remote: Vec<PluginRemote>,
    /// The host takes `agent.install` (decision 133). An old host does not,
    /// and is never sent one.
    #[serde(default)]
    pub agent_install: bool,
    /// The host carries `child.workspace` to its isolation helper (decision
    /// 137-3). Only an isolated host says so; any other is never sent one.
    #[serde(default)]
    pub child_workspaces: bool,
    /// The host takes `workspace.create` (decision 141c). An old host does
    /// not, and is never sent one.
    #[serde(default)]
    pub workspace_create: bool,
    /// Whether the host checks who connects for a session (decision 135d).
    /// An old host does not say, and is `unavailable: old_host`.
    #[serde(default, deserialize_with = "identity_or_unavailable")]
    pub identity: Identity,
    /// Whether each session runs as its own identity, from the host's
    /// self-test (decision 136j). The same three states and the same fail
    /// closed reading: an old host is `unavailable: old_host`, anything this
    /// server does not know is never `verified`.
    #[serde(default, deserialize_with = "identity_or_unavailable")]
    pub isolation: Isolation,
    /// Each listed workspace's canonical directory, so WS-9 can tell two
    /// names for one directory apart from two directories (137-2). An old
    /// host does not say, and then any two of its workspaces may be one.
    #[serde(default)]
    pub workspace_paths: HashMap<String, String>,
    /// Who the host's processes run as and the isolation it is set to
    /// (decision 151). An old host does not say; a malformed one is `None`.
    #[serde(default, deserialize_with = "execution_or_none")]
    pub execution: Option<Execution>,
    /// The host types a Shell's `typed_input` (153-S3). An old host does
    /// not, and such a launch is refused `host_cannot_type`.
    #[serde(default)]
    pub typed_input: bool,
    /// The host answers `diag` with its live diagnostics bundle (decision
    /// 162-2). An old host does not say, and is never asked: its gather
    /// result is `no_reply`, not a request it silently drops.
    #[serde(default)]
    pub diag: bool,
}

impl Capabilities {
    /// `(name, canonical directory)` of each workspace the host lists, never
    /// a child's own (151 N6): where a `cwd` may be.
    pub fn listed_workspace_paths(&self) -> Vec<(String, String)> {
        self.workspaces
            .iter()
            .filter_map(|name| {
                let path = self.workspace_paths.get(name)?;
                Some((name.clone(), path.clone()))
            })
            .collect()
    }
}

/// A host's session isolation (decision 136j), shaped as [`Identity`] is.
pub type Isolation = Identity;

/// Who a host's processes run as (decision 151): its account (`None` when
/// the host could not name it) and its `isolation` setting. Status only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Execution {
    #[serde(default)]
    pub account: Option<String>,
    pub isolation: String,
}

const EXECUTION_WORD_MAX: usize = 256;

/// A host's `execution.isolation` when it runs every session as itself.
pub const ISOLATION_OFF: &str = "off";

fn execution_or_none<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<Execution>, D::Error> {
    let value = serde_json::Value::deserialize(d)?;
    let Ok(mut e) = serde_json::from_value::<Execution>(value) else {
        return Ok(None);
    };
    for field in [e.account.as_mut(), Some(&mut e.isolation)]
        .into_iter()
        .flatten()
    {
        truncate(field, EXECUTION_WORD_MAX);
    }
    Ok(Some(e))
}

fn truncate(s: &mut String, max: usize) {
    if s.len() > max {
        let mut end = max;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
    }
}

/// Who a session ran as, from its host's report at its first `running`
/// (decision 151); kept as it was, whatever the host says since.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RanAs {
    pub account: Option<String>,
    pub isolation: Isolation,
    pub identity: Identity,
}

/// Which of a host's two self-reported labels, alike in shape but kept apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostLabel {
    Identity,
    Isolation,
}

impl HostLabel {
    pub fn name(self) -> &'static str {
        match self {
            Self::Identity => "identity",
            Self::Isolation => "isolation",
        }
    }
}

/// A host's bridge identity (decision 135d): `verified`, `unsupported` or
/// `unavailable`, with the mechanism and the reason as the host gave them.
/// Only `verified` means the host checks every connection's peer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub state: String,
    pub mechanism: Option<String>,
    pub reason: Option<String>,
}

pub const IDENTITY_VERIFIED: &str = "verified";
pub const IDENTITY_UNSUPPORTED: &str = "unsupported";
pub const IDENTITY_UNAVAILABLE: &str = "unavailable";

impl Default for Identity {
    fn default() -> Self {
        Self::unavailable("old_host")
    }
}

impl Identity {
    fn unavailable(reason: &str) -> Self {
        Self {
            state: IDENTITY_UNAVAILABLE.into(),
            mechanism: None,
            reason: Some(reason.into()),
        }
    }

    pub fn verified(&self) -> bool {
        self.state == IDENTITY_VERIFIED
    }

    /// A host's words, kept short: they reach every client's host list.
    fn bounded(mut self) -> Self {
        for s in [&mut self.mechanism, &mut self.reason]
            .into_iter()
            .flatten()
        {
            truncate(s, IDENTITY_WORD_MAX);
        }
        self
    }
}

const IDENTITY_WORD_MAX: usize = 64;

/// Fails closed: a field that is null, malformed or names a state this server
/// does not know is never `verified`, and never refuses the host's `hello`.
fn identity_or_unavailable<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Identity, D::Error> {
    let value = serde_json::Value::deserialize(d)?;
    if value.is_null() {
        return Ok(Identity::default());
    }
    Ok(match serde_json::from_value::<Identity>(value) {
        Ok(i)
            if [
                IDENTITY_VERIFIED,
                IDENTITY_UNSUPPORTED,
                IDENTITY_UNAVAILABLE,
            ]
            .contains(&i.state.as_str()) =>
        {
            i
        }
        _ => Identity::unavailable("unrecognised"),
    }
    .bounded())
}

/// At most this many entries in each of a session's 131a lists.
const MCP_NOTICE_MAX: usize = 200;

/// A plugin's remote MCP server as a host reports it (131g). The URL as
/// declared, unexpanded; at most the *name* of a header the plugin fills
/// from the environment. Never a header value, env value or client id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginRemote {
    pub agent: String,
    pub plugin: String,
    #[serde(default)]
    pub plugin_version: Option<String>,
    pub server: String,
    #[serde(default)]
    pub transport: String,
    pub url: String,
    #[serde(default)]
    pub templated: bool,
    #[serde(default)]
    pub auth_hint: Option<String>,
}

impl Capabilities {
    /// Whether the host stages pasted images. 0.7.0 did (85e) before it said
    /// so; from 0.7.1 the host says `images`.
    pub fn stages_images(&self) -> bool {
        self.images || version_at_least(&self.version, (0, 7, 0))
    }
}

/// `0.7.0`, `0.7.0-rc.1` or `0.7.0+build` against `(major, minor, patch)`;
/// anything unreadable is older.
fn version_at_least(version: &str, min: (u64, u64, u64)) -> bool {
    let core = version.split(['-', '+']).next().unwrap_or("");
    let mut parts = core.split('.').map(|p| p.parse::<u64>());
    match (parts.next(), parts.next(), parts.next()) {
        (Some(Ok(a)), Some(Ok(b)), Some(Ok(c))) => (a, b, c) >= min,
        _ => false,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderCap {
    pub id: String,
    pub kind: String,
    #[serde(default)]
    pub interactions: Vec<String>,
    pub available: bool,
    /// Whether the host can give this provider's sessions their own MCP
    /// servers (decision 130a). `None` from an older host, or for an id it
    /// has no adapter for: granted as before.
    #[serde(default)]
    pub mcp: Option<bool>,
    /// What the host found installed (decision 133). Each of these is absent
    /// from an older host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// `storm` (installed by the host, so removable) or `system`; absent when
    /// not installed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installable: Option<bool>,
    /// Why not, when `installable` is false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_blocked: Option<String>,
    /// False for an agent whose download has no published checksum.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checksum_verified: Option<bool>,
    /// The newest version the host can install.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest: Option<String>,
    /// The agent's sign-in command (153-S3), the server's own: never read
    /// from a host. Null for an agent without one.
    #[serde(default, skip_deserializing)]
    pub login_command: Option<&'static str>,
    /// Whether the host found the agent signed in (153-S4): absent while it
    /// cannot tell, and from an older host. A host's `"signed_in"` or
    /// `"signed_out"` is taken too; anything else is unknown.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "signed_in_state"
    )]
    pub signed_in: Option<bool>,
}

fn signed_in_state<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<bool>, D::Error> {
    Ok(match serde_json::Value::deserialize(d)? {
        serde_json::Value::Bool(b) => Some(b),
        serde_json::Value::String(s) if s == "signed_in" => Some(true),
        serde_json::Value::String(s) if s == "signed_out" => Some(false),
        _ => None,
    })
}

/// One session in a host's `hello`.
#[derive(Debug, Clone, Deserialize)]
pub struct ReportedSession {
    pub id: String,
    #[serde(flatten)]
    pub status: StatusReport,
    #[serde(default)]
    pub output_end_offset: u64,
}

/// A status a host reports for one of its sessions.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct StatusReport {
    pub status: String,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub end_reason: Option<String>,
    /// The agent's name for the session (D15 AM43). Null changes nothing.
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub activity: Option<String>,
    /// `permission_prompt` while the agent's own prompt waits for a person,
    /// from a host whose hooks report it for the adapter (134-9).
    #[serde(default)]
    pub attention: Option<String>,
    /// Where `attention` came from (144b): `provider_hook` (the default, as
    /// the hooks of 134-9 report it) or `output_pattern`.
    #[serde(default)]
    pub attention_source: Option<String>,
    /// Where `activity` came from (144b): `output_pattern` (the default, as
    /// AM42's terminal title reports it) or `provider_hook`.
    #[serde(default)]
    pub activity_source: Option<String>,
    /// The program's own OSC 7501 root record (decision 155, AM113):
    /// `Some(None)` when none is live, `None` when the report does not say.
    #[serde(default, deserialize_with = "program::lenient")]
    pub program_status: Option<Option<program::ProgramReport>>,
    /// The brightness its client last answered the program's OSC 10/11
    /// query with (157g), sent on change; absent from an older host.
    #[serde(default)]
    pub terminal_answered: Option<String>,
    /// Whether the program has DEC 2031 (colour-scheme reports) on, sent on
    /// change (decision 157's theme catch-up fix); absent from an older
    /// host.
    #[serde(default)]
    pub terminal_scheme_report: Option<bool>,
    #[serde(default)]
    pub signal: Option<i32>,
    /// The agent's own id for the conversation (decision 89). Null changes
    /// nothing.
    #[serde(default)]
    pub harness_session: Option<String>,
    /// The MCP servers the session will not have, and why (131a); carried by
    /// the first `running` report only.
    #[serde(default)]
    pub mcp_skipped: Option<Vec<SkippedServer>>,
    /// The plugins' local servers it runs outside the gateway (131a).
    #[serde(default)]
    pub mcp_plugin_local: Option<Vec<String>>,
    /// A spawned child's own workspace as its host made it (137-1); carried
    /// by its first `running` report only.
    #[serde(default)]
    pub child_workspace: Option<ChildWorkspace>,
    /// OSC 9/777/99 desktop notifications queued since the host's last
    /// report (decision 161, AM126). Absent from an older host.
    #[serde(default)]
    pub terminal_notice: Option<Vec<TerminalNoticeItem>>,
    /// How many more the host's own per-minute cap dropped since its last
    /// report.
    #[serde(default)]
    pub terminal_notice_dropped: Option<u32>,
}

/// One OSC 9/777/99 notification as a host reports it (decision 161,
/// AM126): never answered, never shown raw — `notifications::record_terminal_notices`
/// sanitises it exactly as `notify`'s own `title`/`body`. `seq` is the
/// host's own per-session counter, assigned once per notice, so a retried
/// status post carries the same value every time.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct TerminalNoticeItem {
    pub seq: u64,
    #[serde(default)]
    pub title: Option<String>,
    pub body: String,
    pub source_form: String,
}

/// A spawned child's own workspace (decision 137): a clone of its parent's
/// committed `HEAD` (W2) or a scratch directory beside a read-only view of
/// the parent's (W3). Where it is stays the host's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChildWorkspace {
    /// `clone` or `scratch`.
    pub mode: String,
    /// The commit a clone starts from: the base an Apply's diff is against.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Submodules and large-file pointers were not materialized (137b).
    #[serde(default)]
    pub submodules: bool,
    #[serde(default)]
    pub large_files: bool,
}

impl ChildWorkspace {
    /// What a host may say, and nothing longer: a hex commit, a branch of
    /// the clone's own characters.
    fn valid(&self) -> bool {
        let hex = |c: &str| matches!(c.len(), 40 | 64) && c.bytes().all(|b| b.is_ascii_hexdigit());
        let branch = |b: &str| {
            !b.is_empty()
                && b.len() <= 255
                && b.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._/-+@".contains(&c))
        };
        match self.mode.as_str() {
            "clone" => {
                self.commit.as_deref().is_some_and(hex) && self.branch.as_deref().is_none_or(branch)
            }
            "scratch" => self.commit.is_none() && self.branch.is_none(),
            _ => false,
        }
    }
}

/// One server a session will not have (131a), by name only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedServer {
    pub name: String,
    pub source: String,
    pub reason: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Hello {
    #[serde(flatten)]
    pub capabilities: Capabilities,
    #[serde(default)]
    pub sessions: Vec<ReportedSession>,
    #[serde(default)]
    pub last_cmd_seq: u64,
}

/// A launch request (freeze §11.1).
#[derive(Debug, Clone, Deserialize)]
pub struct Launch {
    pub host_id: String,
    pub workspace: String,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default = "terminal")]
    pub interaction: String,
    pub terminal: TerminalSize,
    /// The note the session starts from.
    #[serde(default)]
    pub context: Option<ContextRef>,
    /// The one vault the session may write to; absent is read only.
    #[serde(default)]
    pub write_vault_id: Option<String>,
    /// The pre-v2 toggle. Accepted from older clients, never honoured as
    /// writes: without a vault it launches read only, and the launch says so.
    #[serde(default)]
    pub allow_vault_writes: bool,
    /// An ended session whose conversation this one reopens (decision 89).
    /// Its host, workspace, provider, note and write vault are the old
    /// session's, whatever else the request says.
    #[serde(default)]
    pub resume_of: Option<String>,
    /// The crew the session joins, last, or a new crew it starts (decision
    /// 138h). A resume ignores it and joins its predecessor's crew.
    #[serde(default)]
    pub crew: Option<LaunchCrew>,
    /// A Kit role note (138f): handed to the agent beside the context note,
    /// and the session's first role label. A resume ignores it.
    #[serde(default)]
    pub role: Option<ContextRef>,
    /// Launch with the spawn switch on (141e). Refused unless the session
    /// could be offered the spawn tools: it reads Storm, runs a spawning
    /// adapter and C0 holds.
    #[serde(default)]
    pub spawn: bool,
    /// Its children write to its write vault (151m). Refused
    /// `children_write_unavailable` without `spawn` and a write vault. A
    /// resume keeps its predecessor's.
    #[serde(default)]
    pub children_write: bool,
    /// The "Notifies you" capability (Q3): absent falls back to the
    /// account's "New sessions can notify you" default
    /// (`notification_prefs.agent_default_on`). A resume keeps its
    /// predecessor's.
    #[serde(default)]
    pub notify: Option<bool>,
    /// The model the agent starts on (145b): checked for its agent, else
    /// `model_unavailable`. A resume keeps its predecessor's.
    #[serde(default)]
    pub model: Option<String>,
    /// The permission mode (146b, 151 N5): one its agent offers, passed
    /// through as its own flag, else `permission_mode_unavailable`.
    /// `default` passes nothing. A resume keeps its predecessor's.
    #[serde(default)]
    pub permission_mode: Option<String>,
    /// A line typed into a new Shell once it is ready, never followed by
    /// Enter (153-S3): the Sign in fix. Shell only, one line of at most
    /// [`typed::MAX_BYTES`]; a host that cannot type it refuses the launch.
    #[serde(default)]
    pub typed_input: Option<String>,
    /// The brightness the client's terminal answers with (decision 157):
    /// `light` or `dark`, passed to the host. Anything else is ignored, as
    /// an older server ignores the field.
    #[serde(default)]
    pub terminal_brightness: Option<String>,
    /// The ended session a Run again starts from (decision 159): a rerun is
    /// not a choice of write vault, so it is not remembered.
    #[serde(default)]
    pub rerun_of: Option<String>,
}

/// How a client draws a session's terminal (decision 157, 171-8).
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum TerminalBrightness {
    Light,
    Dark,
}

impl TerminalBrightness {
    /// `light` or `dark` from a launch, else nothing.
    fn parse(value: Option<&str>) -> Option<Self> {
        match value {
            Some("light") => Some(Self::Light),
            Some("dark") => Some(Self::Dark),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ContextRef {
    pub vault_id: String,
    pub note_id: String,
}

/// `{id}` joins an existing crew; `{new_name}` starts one.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum LaunchCrew {
    Existing { id: String },
    New { new_name: String },
}

/// The crew a launch puts its session in, once the caller has resolved it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CrewJoin {
    /// An existing crew, as its last member.
    Existing(String),
    /// A new crew holding only this session.
    New { name: String, color: String },
    /// A resume: the crew this ended session is in, right after it. Nothing
    /// when it is in none.
    After(String),
}

/// What the launch resolved before the manager runs it.
#[derive(Debug, Clone, Default)]
pub struct LaunchMeta {
    pub context: Option<store::Context>,
    pub write_vault_id: Option<String>,
    /// Connection id → its display name now, kept with the grants.
    pub integration_names: HashMap<String, String>,
    /// What token sync would deliver to this host (decision 124), before the
    /// provider and the host's capability are known.
    pub provider_credential: Option<&'static str>,
    /// The launch role (138f). Recorded only when the session reads Storm.
    pub role: Option<store::Context>,
    /// The session's first role label, written whatever the agent: the launch
    /// role, or a resumed session's predecessor's label.
    pub label: Option<RoleLabel>,
    pub crew: Option<CrewJoin>,
    /// The person's device, for a switch turned on at launch (141e).
    pub device: Option<String>,
}

/// What a launch did about the MCP Gateway (spec §6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpOutcome {
    /// These connections were granted and sent in `start`.
    Granted(Vec<McpGrant>),
    /// The `shell` provider gets none (G-D9).
    Shell,
    /// The host gives this provider no Storm servers: its writer has not
    /// passed a real-account gate (decisions 130a, 132d).
    Unsupported,
    /// The host has no `mcp_bridge`; the caller announces it.
    OldHost,
}

fn terminal() -> String {
    "terminal".into()
}

#[derive(Debug)]
pub enum AgentError {
    NotFound(&'static str),
    BadRequest(String),
    Conflict(String),
    /// The host's link is down: input and launches cannot reach it.
    HostOffline,
    /// `max_sessions` reached on the host.
    TooManySessions,
    /// The host offers no supported provider (422).
    NoProvider,
    /// A host posting for a session that is not its own.
    NotYours,
    /// A pasted image over [`images::MAX_IMAGE_BYTES`] (413).
    TooLarge,
    /// Not an image, or not the type it says it is (415).
    Unsupported(String),
    /// Too many images in flight (429).
    Busy,
    /// The host's runtime is too old to stage images (409). Carries the
    /// version it reported.
    NoImages(String),
    /// The host did not stage it in time (504).
    Timeout,
    /// The host could not stage it, and said why (502).
    HostFailed(String),
    /// The isolation helper refused a child workspace request, or the host
    /// could not carry it (decision 137-3). The code is the helper's.
    ChildRefused(String),
    /// The host did not make a workspace, and the code says why (141c).
    WorkspaceRefused(String),
    Internal(anyhow::Error),
}

impl From<anyhow::Error> for AgentError {
    fn from(e: anyhow::Error) -> Self {
        Self::Internal(e)
    }
}

type AgentResult<T> = std::result::Result<T, AgentError>;

struct HostLink {
    generation: u64,
    tx: mpsc::UnboundedSender<Envelope>,
    next_seq: u64,
    capabilities: Option<Capabilities>,
    /// The last request the host made, of any kind.
    last_seen: std::time::Instant,
    /// Bumped on every inventory the host reports.
    inventory: watch::Sender<u64>,
    /// This link has sent `hello` or an inventory. What it carried over
    /// from an earlier link says nothing about now, so C0 waits for this.
    reported: bool,
    /// When a person last asked it to look again (153-S4).
    asked: Option<std::time::Instant>,
}

struct SessionLive {
    cache: OutputCache,
    /// `working` / `idle`, as the host last said (D15 AM42).
    activity: Option<String>,
    /// A permission prompt or usage limit waiting, as a gated signal last
    /// said (134-9, 144b).
    attention: Option<String>,
    /// When `attention` last changed to what it is (153a). Not kept across
    /// a server restart: the host's next report starts it again.
    attention_since: Option<String>,
    /// The program's own root record (decision 155), as the host last said.
    program: Option<program::ProgramStatus>,
    /// `working` / `idle` from a gated idle signal only (144b), and its
    /// source.
    health: Option<String>,
    health_source: Option<&'static str>,
    /// When the current idle spell began, by [`AgentManager::clock`], and
    /// whether its `idle_timeout` was written.
    idle_since: Option<std::time::SystemTime>,
    idle_fired: bool,
    /// Bumped on every output and status change. Stream readers wait on it.
    version: watch::Sender<u64>,
    /// The credential kind its `start` named (decision 124): the only one the
    /// host may pull for it.
    credential: Option<&'static str>,
    /// 145e: Storm asked its host to park it, so its host's `parked` is
    /// taken; any other `parked` is a stop.
    parking: bool,
    /// 144c: the unread mark last sent to its host, so each is sent once.
    wake_sent: Option<(&'static str, i64)>,
    /// The terminal brightness its start named (171-8), which its children
    /// start with. Not kept across a restart: a child started after one
    /// gets none.
    terminal_brightness: Option<TerminalBrightness>,
    /// What its client last answered its program's colour query with, as
    /// its host said (157g). In memory: a host's `hello` says it again.
    terminal_answered: Option<TerminalBrightness>,
    /// Whether its program has DEC 2031 on, as its host last said (decision
    /// 157's theme catch-up fix). In memory: a host's `hello` says it again.
    terminal_scheme_report: Option<bool>,
    /// 161-5: the host link generation and highest `seq` of a terminal
    /// notice already accepted from it, so a retried status post never
    /// double-charges the rate limit. A host restart or reconnect gets a
    /// new generation (`AgentManager::connect_host`), whose own counter
    /// starts over, so a lower `seq` under it is accepted again.
    osc_seq: Option<(u64, u64)>,
}

impl SessionLive {
    fn new() -> Self {
        Self {
            terminal_answered: None,
            terminal_scheme_report: None,
            parking: false,
            wake_sent: None,
            terminal_brightness: None,
            cache: OutputCache::new(cache::DEFAULT_CAPACITY),
            activity: None,
            attention: None,
            attention_since: None,
            program: None,
            health: None,
            health_source: None,
            idle_since: None,
            idle_fired: false,
            version: watch::channel(0).0,
            credential: None,
            osc_seq: None,
        }
    }

    fn bump(&self, changes: &changes::Changes) {
        self.version.send_modify(|v| *v += 1);
        changes.touch();
    }
}

#[derive(Default)]
struct Live {
    hosts: HashMap<String, HostLink>,
    sessions: HashMap<String, SessionLive>,
    next_generation: u64,
    /// Whether C0 held for each host when its agents were last told, so a
    /// flip sends `list_changed` once (134-3). Kept across links.
    c0: HashMap<String, bool>,
    /// Cascade targets sent their `end` in this run (134-6, 134-7), with the
    /// generation of the link it went down: one per link, so an `end` lost
    /// with its link is sent again on the next.
    stopping: HashMap<String, u64>,
    /// Starts sent and not yet acknowledged by any report from their host:
    /// the link generation each went down and when. A start is wanted only
    /// on the link it was sent on and only for [`START_ACK_DEADLINE`]; past
    /// either it has failed, and its host is told so if it runs it late.
    starts: HashMap<String, PendingStart>,
    /// When each host that dropped its link in this run last made a request
    /// (153a), for "host offline · last seen".
    last_seen_at: HashMap<String, String>,
    /// The link generation each offline host went down on (161-1): the
    /// Notifier's `host_offline` key, so a reconnect starts a fresh outage
    /// rather than re-raising the one just cleared.
    offline_generation: HashMap<String, u64>,
}

#[derive(Debug, Clone)]
struct PendingStart {
    host: String,
    generation: u64,
    sent: std::time::Instant,
}

/// How long a `start` may wait for its host's first report of it before it
/// has failed: a host that takes a start this late (a VM resumed, a link
/// whose bytes sat in a send buffer) never runs it.
pub const START_ACK_DEADLINE: std::time::Duration = std::time::Duration::from_secs(120);

/// What a host is told when it asks to go on with a start Storm has given up
/// on: it drops the start.
pub const START_UNWANTED: &str = "start_unwanted";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct AgentConfig {
    #[serde(default)]
    default_provider: Option<String>,
}

pub struct AgentManager {
    store: Mutex<Store>,
    live: Mutex<Live>,
    images: Mutex<images::Images>,
    jobs: Mutex<jobs::Jobs>,
    /// `child.workspace` requests waiting for their host's answer.
    children: Mutex<HashMap<String, HostPending>>,
    /// `workspace.create` requests waiting for their host's answer.
    new_workspaces: Mutex<HashMap<String, HostPending>>,
    /// `diag` requests waiting for their host's answer (decision 162-2).
    diag_pending: Mutex<HashMap<String, HostPending>>,
    /// The gateway's answer to "any ssh credential in scope here" (165-3);
    /// none until the server wires it, which means none.
    ssh_scope: Mutex<Option<SshScope>>,
    /// The same for http credentials (165-6).
    http_scope: Mutex<Option<HttpScope>>,
    config_path: PathBuf,
    config: Mutex<AgentConfig>,
    /// The signals taken from hosts (134-9, 144b).
    signals: Mutex<&'static [attention::GatedSignal]>,
    /// Added to the wall clock that times idle spells; only tests move it.
    clock_skew: Mutex<std::time::Duration>,
    /// The agents whose final message is a round's result (145c).
    result_sources: Mutex<&'static [round::ResultSource]>,
    /// The agents Storm may wake (144c, 145d).
    wakes: Mutex<&'static [events::GatedWake]>,
    /// The agents whose children's words are kept (145g), and those words.
    said_gate: Mutex<&'static [&'static str]>,
    said: Mutex<said::Said>,
    /// Something a wake mark depends on changed outside the event queue:
    /// a message, a read, a host's return.
    pub(crate) wake_poke: tokio::sync::Notify,
    /// Bumped whenever the delete requests a client lists change (149).
    deletes_changed: watch::Sender<u64>,
    /// The Notifier's own memory (161-1): each session's last-seen snapshot,
    /// so a transition is only ever read from two states this server itself
    /// observed, and what has already been said about an outage or a child.
    notify_memory: Mutex<notifications::NotifierMemory>,
    /// Bumped on any inbox, prefs, mute or pause change `/v1/agent/events`
    /// cares about (161-1).
    notify_changed: watch::Sender<u64>,
    /// Live `/v1/agent/events` connections and whether each is active
    /// right now (161-4's deliver hint), keyed by connection id, not
    /// device id. In memory only, like the session list's own live state
    /// — a restart simply forgets who was looking, and every connection
    /// re-reports on its next connect.
    presence: Mutex<HashMap<(String, String), notifications::Presence>>,
    /// One deliver hint per notice id, computed once (161-4 review item
    /// 4).
    deliver_cache: Mutex<notifications::DeliverCache>,
    /// Notices whose cached hint named `toast:<device>`, waiting out that
    /// device's 15s grace (161h item 2) before a disconnect no longer
    /// triggers the `os` fallback.
    pending_toasts: Mutex<std::collections::VecDeque<notifications::PendingToast>>,
    changes: changes::Changes,
    /// 161-9: the ntfy token's secret-at-rest key, loaded once at boot
    /// (`state/agent/keys/ntfy.key`) — never re-read per request.
    ntfy_key: ntfy::SecretKey,
    #[cfg(test)]
    pub(crate) record_reads: std::sync::atomic::AtomicUsize,
}

/// How soon a person's refresh may ask the same host again (153-S4).
const REFRESH_EVERY: std::time::Duration = std::time::Duration::from_secs(10);

/// How long a paste waits for its host to stage the image.
const IMAGE_DEADLINE: std::time::Duration = if cfg!(test) {
    std::time::Duration::from_millis(300)
} else {
    std::time::Duration::from_secs(30)
};

/// How long a child workspace request waits for its host: an export or an
/// Apply runs in a unit whose own limit is 600 s, and the host waits 660 s
/// for the helper.
const CHILD_DEADLINE: std::time::Duration = if cfg!(test) {
    std::time::Duration::from_millis(300)
} else {
    std::time::Duration::from_secs(700)
};

struct HostPending {
    host: String,
    done: tokio::sync::oneshot::Sender<std::result::Result<serde_json::Value, String>>,
}

/// How long a new workspace waits for its host: a `mkdir` and a `git init`.
const WORKSPACE_DEADLINE: std::time::Duration = if cfg!(test) {
    std::time::Duration::from_millis(300)
} else {
    std::time::Duration::from_secs(30)
};

/// What a `child.workspace` request does on the host's helper.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildOp {
    List,
    Export,
    Import,
    Dispose,
}

impl ChildOp {
    fn name(self) -> &'static str {
        match self {
            Self::List => "list",
            Self::Export => "export",
            Self::Import => "import",
            Self::Dispose => "dispose",
        }
    }
}

/// A staged image: the path the client pastes.
#[derive(Debug, Clone, Serialize)]
pub struct StagedImage {
    pub image: String,
    pub path: String,
}

/// A host's live state, for the host list.
#[derive(Debug, Clone, Serialize)]
pub struct HostLive {
    pub online: bool,
    pub capabilities: Option<Capabilities>,
}

fn now() -> String {
    crate::index::now_rfc3339()
}

/// A child's export's commits (a clone's) and what there is to take in it:
/// its commits or changed files, or a scratch directory's files. Cut lists
/// count what the helper `omitted` too.
fn review_counts(export: &serde_json::Value) -> Option<(Option<i64>, i64)> {
    let listed = |key: &str| {
        let shown = export[key].as_array().map_or(0, |a| a.len() as i64);
        shown + export["omitted"][key].as_i64().unwrap_or(0)
    };
    match export["mode"].as_str()? {
        "clone" => {
            let commits = listed("commits");
            Some((Some(commits), commits.max(listed("files"))))
        }
        "scratch" => Some((
            None,
            export["file_count"]
                .as_i64()
                .unwrap_or_else(|| listed("files")),
        )),
        _ => None,
    }
}

impl AgentManager {
    /// Opens `state/agent/`, and marks every session that had not ended
    /// `unknown` until its host reports in.
    pub fn open(state_dir: &Path) -> Result<Self> {
        let dir = state_dir.join("agent");
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let store = Store::open(&dir.join("agent.db"))?;
        let unknown = store.mark_unknown_on_boot()?;
        if unknown > 0 {
            tracing::info!(
                sessions = unknown,
                "agent sessions are unknown until their hosts reconnect"
            );
        }
        let config_path = dir.join("config.json");
        let config = std::fs::read_to_string(&config_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let ntfy_key = ntfy::load_or_create_key(state_dir)?;
        Ok(Self {
            store: Mutex::new(store),
            live: Mutex::new(Live::default()),
            images: Mutex::new(images::Images::default()),
            jobs: Mutex::new(jobs::Jobs::default()),
            children: Mutex::new(HashMap::new()),
            new_workspaces: Mutex::new(HashMap::new()),
            diag_pending: Mutex::new(HashMap::new()),
            ssh_scope: Mutex::new(None),
            http_scope: Mutex::new(None),
            config_path,
            config: Mutex::new(config),
            signals: Mutex::new(attention::GATED_SIGNALS),
            clock_skew: Mutex::new(std::time::Duration::ZERO),
            result_sources: Mutex::new(round::RESULT_SOURCES),
            wakes: Mutex::new(events::WAKE),
            said_gate: Mutex::new(said::SAID),
            said: Mutex::new(said::Said::default()),
            wake_poke: tokio::sync::Notify::new(),
            deletes_changed: watch::channel(0).0,
            notify_memory: Mutex::new(notifications::NotifierMemory::new(now())),
            notify_changed: watch::channel(0).0,
            presence: Mutex::new(HashMap::new()),
            deliver_cache: Mutex::new(notifications::DeliverCache::default()),
            pending_toasts: Mutex::new(std::collections::VecDeque::new()),
            changes: changes::Changes::new(),
            ntfy_key,
            #[cfg(test)]
            record_reads: Default::default(),
        })
    }

    // ---- configuration -------------------------------------------------

    pub fn default_provider(&self) -> String {
        self.config
            .lock()
            .unwrap()
            .default_provider
            .clone()
            .unwrap_or_else(|| DEFAULT_PROVIDER.into())
    }

    pub fn set_default_provider(&self, provider: &str) -> Result<()> {
        let mut config = self.config.lock().unwrap();
        config.default_provider = Some(provider.to_string());
        crate::fsutil::write_atomic(
            &self.config_path,
            serde_json::to_string_pretty(&*config)?.as_bytes(),
        )
    }

    // ---- the host link -------------------------------------------------

    /// A host opened its link. Any older link for it is dropped, which ends
    /// that stream. Returns the generation that identifies this link.
    pub fn connect_host(&self, host_id: &str) -> (u64, mpsc::UnboundedReceiver<Envelope>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut live = self.live.lock().unwrap();
        live.next_generation += 1;
        let generation = live.next_generation;
        let capabilities = live.hosts.remove(host_id).and_then(|h| h.capabilities);
        live.hosts.insert(
            host_id.to_string(),
            HostLink {
                generation,
                tx,
                next_seq: 1,
                capabilities,
                last_seen: std::time::Instant::now(),
                inventory: watch::channel(0).0,
                reported: false,
                asked: None,
            },
        );
        tracing::info!(host = host_id, generation, "runtime host connected");
        (generation, rx)
    }

    /// The link of `generation` closed. A newer link is left alone.
    pub fn disconnect_host(&self, host_id: &str, generation: u64) {
        {
            let mut live = self.live.lock().unwrap();
            match live.hosts.get(host_id) {
                Some(link) if link.generation == generation => {
                    let seen = crate::index::rfc3339_minus_secs(
                        &now(),
                        link.last_seen.elapsed().as_secs() as i64,
                    );
                    live.hosts.remove(host_id);
                    live.last_seen_at.insert(host_id.to_string(), seen);
                    live.offline_generation
                        .insert(host_id.to_string(), generation);
                }
                _ => return,
            }
        }
        tracing::info!(host = host_id, generation, "runtime host disconnected");
        self.views_changed();
        // A start that went down this link and was never reported has
        // failed: the host may still read it from a stale connection, and
        // must not run it then.
        let unstarted: std::collections::HashSet<String> = {
            let mut live = self.live.lock().unwrap();
            let gone: Vec<String> = live
                .starts
                .iter()
                .filter(|(_, p)| p.host == host_id && p.generation == generation)
                .map(|(id, _)| id.clone())
                .collect();
            for id in &gone {
                live.starts.remove(id);
            }
            gone.into_iter().collect()
        };
        // Its other sessions are unknown until it reconnects and reports
        // them. A parked child has no process there to be unsure of (145e).
        let _ = self.transition_host_sessions(host_id, events::HOST_PROCESS, |r| {
            if r.is_ended() || r.status == "parked" {
                None
            } else if unstarted.contains(&r.id) {
                Some((
                    "failed".to_string(),
                    Some("start_failure".to_string()),
                    None,
                    None,
                ))
            } else {
                Some(("unknown".to_string(), None, None, None))
            }
        });
    }

    /// The host made a request. Returns whether it has a link.
    pub fn touch(&self, host_id: &str) -> bool {
        match self.live.lock().unwrap().hosts.get_mut(host_id) {
            Some(link) => {
                link.last_seen = std::time::Instant::now();
                true
            }
            None => false,
        }
    }

    /// Drops the link of every heartbeating host that has made no request for
    /// `silence` (B-1). A sleeping Mac's link looks healthy from here: TCP
    /// keeps accepting the keepalives into its send buffer for many minutes.
    /// Dropping it marks the host offline and its sessions `unknown`, so input
    /// is refused instead of queued onto a dead stream. Returns the hosts
    /// dropped.
    pub fn reap_silent(&self, silence: std::time::Duration) -> Vec<String> {
        let silent: Vec<(String, u64, u64)> = self
            .live
            .lock()
            .unwrap()
            .hosts
            .iter()
            .filter(|(_, link)| {
                link.capabilities.as_ref().is_some_and(|c| c.heartbeat)
                    && link.last_seen.elapsed() > silence
            })
            .map(|(id, link)| {
                (
                    id.clone(),
                    link.generation,
                    link.last_seen.elapsed().as_secs(),
                )
            })
            .collect();
        for (host, generation, silent_s) in &silent {
            tracing::warn!(
                host,
                generation,
                silent_s,
                "runtime host silent: dropping its link"
            );
            self.disconnect_host(host, *generation);
        }
        silent.into_iter().map(|(host, ..)| host).collect()
    }

    #[cfg(test)]
    pub fn is_online(&self, host_id: &str) -> bool {
        self.live.lock().unwrap().hosts.contains_key(host_id)
    }

    /// When an offline host last made a request, if it dropped its link in
    /// this run of the server.
    pub fn host_last_seen(&self, host_id: &str) -> Option<String> {
        self.live.lock().unwrap().last_seen_at.get(host_id).cloned()
    }

    /// Every host offline in this run of the server, with when it was last
    /// seen and the link generation its outage began on (161-1's
    /// `host_offline`). A host this server has never seen connect at all
    /// (so never disconnected either) is not here, which is right: nothing
    /// is known of when it went offline.
    pub(super) fn offline_hosts(&self) -> Vec<(String, String, u64)> {
        let live = self.live.lock().unwrap();
        live.last_seen_at
            .iter()
            .filter(|(id, _)| !live.hosts.contains_key(id.as_str()))
            .map(|(id, seen)| {
                (
                    id.clone(),
                    seen.clone(),
                    live.offline_generation.get(id).copied().unwrap_or(0),
                )
            })
            .collect()
    }

    /// The end of a session's output as the server's cache holds it: a byte
    /// offset in the host's ring, which only grows (153c). `None` until its
    /// host has posted any in this run of the server.
    pub fn output_end(&self, session_id: &str) -> Option<u64> {
        let live = self.live.lock().unwrap();
        let s = live.sessions.get(session_id)?;
        s.cache.initialized().then(|| s.cache.end())
    }

    /// What a session's client last answered its program's colour query
    /// with, as its host said (157g).
    pub fn terminal_answered(&self, session_id: &str) -> Option<TerminalBrightness> {
        self.live
            .lock()
            .unwrap()
            .sessions
            .get(session_id)?
            .terminal_answered
    }

    /// Whether a session's program has DEC 2031 on, as its host last said
    /// (decision 157's theme catch-up fix).
    pub fn terminal_scheme_report(&self, session_id: &str) -> Option<bool> {
        self.live
            .lock()
            .unwrap()
            .sessions
            .get(session_id)?
            .terminal_scheme_report
    }

    /// The terminal brightness a session started with in this run (171-8).
    fn terminal_brightness_of(&self, session_id: &str) -> Option<TerminalBrightness> {
        let live = self.live.lock().unwrap();
        live.sessions.get(session_id)?.terminal_brightness
    }

    pub fn host_live(&self, host_id: &str) -> HostLive {
        let live = self.live.lock().unwrap();
        match live.hosts.get(host_id) {
            Some(link) => HostLive {
                online: true,
                capabilities: link.capabilities.clone(),
            },
            None => HostLive {
                online: false,
                capabilities: None,
            },
        }
    }

    fn send(&self, host_id: &str, command: Command) -> AgentResult<()> {
        let mut live = self.live.lock().unwrap();
        let Some(link) = live.hosts.get_mut(host_id) else {
            tracing::info!(
                host = host_id,
                kind = command.kind(),
                session = command.session(),
                "command not sent: host offline"
            );
            return Err(AgentError::HostOffline);
        };
        // Input, resize and MCP messages are per keystroke or chatty: debug.
        match &command {
            Command::Input { .. } | Command::Resize { .. } | Command::McpMessage { .. } => {
                tracing::debug!(
                    host = host_id,
                    seq = link.next_seq,
                    kind = command.kind(),
                    session = command.session(),
                    "command sent"
                )
            }
            _ => tracing::info!(
                host = host_id,
                seq = link.next_seq,
                kind = command.kind(),
                session = command.session(),
                "command sent"
            ),
        }
        let start = match &command {
            Command::Start { session, .. } => Some(session.clone()),
            _ => None,
        };
        let envelope = Envelope {
            cmd_seq: link.next_seq,
            command,
        };
        link.next_seq += 1;
        let generation = link.generation;
        link.tx
            .send(envelope)
            .map_err(|_| AgentError::HostOffline)?;
        if let Some(session) = start {
            live.starts.insert(
                session,
                PendingStart {
                    host: host_id.to_string(),
                    generation,
                    sent: std::time::Instant::now(),
                },
            );
        }
        Ok(())
    }

    /// The host reported `session`: its start, if one was waiting, arrived.
    fn start_acknowledged(&self, session_id: &str) {
        self.live.lock().unwrap().starts.remove(session_id);
    }

    /// A session Storm has ended that its host says is running (a start it
    /// took late): it is ended there too. Never a status change here.
    fn end_unwanted(&self, host_id: &str, r: &SessionRecord) {
        tracing::warn!(
            host = host_id,
            session = %r.id,
            status = %r.status,
            "the host runs a session that has ended: ending it"
        );
        let _ = self.send(
            host_id,
            Command::End {
                session: r.id.clone(),
            },
        );
    }

    /// Every start whose host has not reported it within `deadline` has
    /// failed (`start_failure`): its host is no longer waited for, and if
    /// it takes the start later it drops it or is told to end it. Returns
    /// the sessions it failed.
    pub fn expire_starts(&self, deadline: std::time::Duration) -> Vec<String> {
        let due: Vec<(String, String)> = {
            let mut live = self.live.lock().unwrap();
            let due: Vec<(String, String)> = live
                .starts
                .iter()
                .filter(|(_, p)| p.sent.elapsed() > deadline)
                .map(|(id, p)| (id.clone(), p.host.clone()))
                .collect();
            for (id, _) in &due {
                live.starts.remove(id);
            }
            due
        };
        let mut failed = Vec::new();
        for (id, host) in due {
            let Ok(Some(mut r)) = self.store.lock().unwrap().get(&id) else {
                continue;
            };
            if r.is_ended() || !matches!(r.status.as_str(), "creating" | "starting" | "unknown") {
                continue;
            }
            tracing::warn!(host = %host, session = %id, "its host never took the start: failed");
            r.status = "failed".into();
            r.end_reason = Some("start_failure".into());
            r.ended_at.get_or_insert_with(now);
            if self.update_record(&r, events::HOST_PROCESS).is_ok() {
                self.forget_stop(&r);
                self.bump(&r.id);
                failed.push(id);
            }
        }
        failed
    }

    /// Applies `change` to every session on `host_id`. `change` returns the
    /// new `(status, end_reason, exit_code, signal)`, or `None` to leave it.
    fn transition_host_sessions(
        &self,
        host_id: &str,
        source: &'static str,
        change: impl Fn(&SessionRecord) -> Option<(String, Option<String>, Option<i32>, Option<i32>)>,
    ) -> Result<()> {
        let records = self.store.lock().unwrap().for_host(host_id)?;
        for mut r in records {
            if let Some((status, reason, exit, signal)) = change(&r) {
                let ending = matches!(status.as_str(), "completed" | "failed" | "stopped");
                r.status = status;
                if ending {
                    r.end_reason = reason;
                    r.exit_code = exit;
                    r.signal = signal;
                    r.ended_at.get_or_insert_with(now);
                }
                // Nothing a gated signal said holds once the link is gone
                // (144b): the idle spell starts again from its next report.
                if let Some(s) = self.live.lock().unwrap().sessions.get_mut(&r.id) {
                    s.health = None;
                    s.health_source = None;
                    s.idle_since = None;
                }
                self.update_record(&r, source)?;
                self.forget_stop(&r);
                self.bump(&r.id);
            }
        }
        Ok(())
    }

    /// An ended session is no longer a cascade target to stop.
    fn forget_stop(&self, r: &SessionRecord) {
        if r.is_ended() {
            self.live.lock().unwrap().stopping.remove(&r.id);
        }
    }

    fn bump(&self, session_id: &str) {
        let mut live = self.live.lock().unwrap();
        live.sessions
            .entry(session_id.to_string())
            .or_insert_with(SessionLive::new)
            .bump(&self.changes);
    }

    /// Reconciles from a host's `hello` (freeze §13):
    /// - Sessions it reports take their reported state.
    /// - Its sessions that are not ended and not reported become
    ///   `failed (lost)`.
    /// - Live sessions whose output cache is empty are asked to replay.
    pub fn hello(&self, host_id: &str, hello: Hello) -> AgentResult<()> {
        tracing::info!(
            host = host_id,
            sessions = hello.sessions.len(),
            last_cmd_seq = hello.last_cmd_seq,
            "runtime host hello"
        );
        let identity = hello.capabilities.identity.clone();
        let isolation = hello.capabilities.isolation.clone();
        let execution = hello.capabilities.execution.clone();
        {
            let mut live = self.live.lock().unwrap();
            let link = live.hosts.get_mut(host_id).ok_or(AgentError::HostOffline)?;
            link.capabilities = Some(hello.capabilities);
            link.reported = true;
        }
        self.record_label(HostLabel::Identity, host_id, &identity);
        self.record_label(HostLabel::Isolation, host_id, &isolation);
        self.record_execution(host_id, execution.as_ref());
        let reported: HashMap<String, ReportedSession> = hello
            .sessions
            .into_iter()
            .map(|s| (s.id.clone(), s))
            .collect();
        let mut replay = Vec::new();
        let records = self.store.lock().unwrap().for_host(host_id)?;
        for mut r in records {
            match reported.get(&r.id) {
                Some(rep) => {
                    self.start_acknowledged(&r.id);
                    if r.is_ended() && matches!(rep.status.status.as_str(), "starting" | "running")
                    {
                        self.end_unwanted(host_id, &r);
                    }
                    if !r.is_ended() {
                        apply_report(&mut r, &rep.status)?;
                        // An end Storm sent before a restart (LT-6).
                        if let Some(reason) = self.storm_stop(&r)? {
                            r.status = "stopped".into();
                            r.end_reason = Some(reason);
                        }
                        self.record_report(&r, &rep.status)?;
                        self.forget_stop(&r);
                        self.bump(&r.id);
                    }
                    let empty = {
                        let live = self.live.lock().unwrap();
                        live.sessions
                            .get(&r.id)
                            .is_none_or(|s| !s.cache.initialized())
                    };
                    if empty && rep.output_end_offset > 0 {
                        replay.push(r.id.clone());
                    }
                }
                // A parked child (145e) runs nowhere: its host has nothing
                // to report of it.
                None if !r.is_ended() && r.status != "creating" && r.status != "parked" => {
                    r.status = "failed".into();
                    r.end_reason = Some("lost".into());
                    r.ended_at.get_or_insert_with(now);
                    self.update_record(&r, events::HOST_PROCESS)?;
                    self.forget_stop(&r);
                    self.bump(&r.id);
                }
                None => {}
            }
        }
        for session in replay {
            self.send(host_id, Command::Replay { session, from: 0 })?;
        }
        self.reassess_spawn_gate(host_id);
        self.forget_wakes_sent(host_id);
        Ok(())
    }

    /// Asks a host to re-report its inventory, then waits up to `wait` for its
    /// answer. Sent when a client asks for a host's workspaces, so a directory
    /// created since the last report is in this look, not the next one (S1:
    /// a workspace cloned after the host linked showed up only on a second
    /// look). Best-effort: an offline host returns at once.
    pub async fn refresh_and_wait(&self, host_id: &str, wait: std::time::Duration) {
        let rx = self
            .live
            .lock()
            .unwrap()
            .hosts
            .get(host_id)
            .map(|link| link.inventory.subscribe());
        let Some(mut rx) = rx else { return };
        rx.borrow_and_update();
        if self.send(host_id, Command::Refresh).is_err() {
            return;
        }
        let _ = tokio::time::timeout(wait, rx.changed()).await;
    }

    /// Asks every linked host to look again, its agents' sign-in included
    /// (153-S4); a host asked within [`REFRESH_EVERY`] is not asked again.
    /// The answer arrives as an inventory. Returns how many were asked.
    pub fn refresh_hosts(&self) -> usize {
        let due: Vec<String> = {
            let mut live = self.live.lock().unwrap();
            live.hosts
                .iter_mut()
                .filter(|(_, link)| link.asked.is_none_or(|at| at.elapsed() >= REFRESH_EVERY))
                .map(|(id, link)| {
                    link.asked = Some(std::time::Instant::now());
                    id.clone()
                })
                .collect()
        };
        due.iter()
            .filter(|id| self.send(id, Command::Refresh).is_ok())
            .count()
    }

    pub fn inventory(&self, host_id: &str, capabilities: Capabilities) -> AgentResult<()> {
        let identity = capabilities.identity.clone();
        let isolation = capabilities.isolation.clone();
        let execution = capabilities.execution.clone();
        {
            let mut live = self.live.lock().unwrap();
            let link = live.hosts.get_mut(host_id).ok_or(AgentError::HostOffline)?;
            link.capabilities = Some(capabilities);
            link.reported = true;
            link.inventory.send_modify(|v| *v += 1);
        }
        self.record_label(HostLabel::Identity, host_id, &identity);
        self.record_label(HostLabel::Isolation, host_id, &isolation);
        self.record_execution(host_id, execution.as_ref());
        self.reassess_spawn_gate(host_id);
        Ok(())
    }

    /// Never fails the report it came with: the label it keeps is for while
    /// the host is away, and the link's own copy is what calls are judged by.
    fn record_label(&self, kind: HostLabel, host_id: &str, label: &Identity) {
        let store = self.store.lock().unwrap();
        let stored = store.host_label(kind, host_id);
        if matches!(&stored, Ok(Some(known)) if known == label) {
            return;
        }
        tracing::info!(
            host = host_id,
            state = label.state,
            reason = label.reason.as_deref(),
            "runtime host {}",
            kind.name()
        );
        if let Err(e) = store.set_host_label(kind, host_id, label, &now()) {
            tracing::warn!(error = %e, host = host_id, "could not record a host's {}", kind.name());
        }
    }

    /// Kept for while the host is away (151); never fails the report.
    fn record_execution(&self, host_id: &str, execution: Option<&Execution>) {
        let store = self.store.lock().unwrap();
        if matches!(store.host_execution(host_id), Ok(known) if known.as_ref() == execution) {
            return;
        }
        if let Err(e) = store.set_host_execution(host_id, execution, &now()) {
            tracing::warn!(error = %e, host = host_id, "could not record a host's execution");
        }
    }

    /// Who a host's processes run as (151): its live link's word, else what
    /// it last said. `None` for a host that never said.
    pub fn host_execution(&self, host_id: &str) -> Result<Option<Execution>> {
        if let Some(live) = self.with_live(host_id, |caps| caps.execution.clone()) {
            return Ok(live);
        }
        self.store.lock().unwrap().host_execution(host_id)
    }

    /// A host's Limits (152a): what its owner set, else the defaults.
    pub fn host_limits(&self, host_id: &str) -> Result<store::spawn::HostLimits> {
        self.store.lock().unwrap().host_limits(host_id)
    }

    /// Answers the Limits replaced. New starts are counted against them at
    /// once; nothing running is ended or parked (152f).
    pub fn set_host_limits(
        &self,
        host_id: &str,
        limits: &store::spawn::HostLimits,
        by: &str,
    ) -> Result<store::spawn::HostLimits> {
        self.store
            .lock()
            .unwrap()
            .set_host_limits(host_id, limits, by, &now())
    }

    pub fn ran_as_of(&self, session_id: &str) -> Result<Option<RanAs>> {
        self.store.lock().unwrap().ran_as(session_id)
    }

    #[cfg(test)]
    pub fn forget_ran_as_for_tests(&self, session_id: &str) {
        self.store
            .lock()
            .unwrap()
            .forget_ran_as_for_tests(session_id);
    }

    /// A session's first `running` keeps who it ran as (151): the host's
    /// account, isolation and identity as they were then.
    fn record_ran_as(&self, host_id: &str, session_id: &str) -> AgentResult<()> {
        let ran = RanAs {
            account: self.host_execution(host_id)?.and_then(|e| e.account),
            isolation: self
                .host_label(HostLabel::Isolation, host_id)?
                .unwrap_or_default(),
            identity: self
                .host_label(HostLabel::Identity, host_id)?
                .unwrap_or_default(),
        };
        self.store
            .lock()
            .unwrap()
            .record_ran_as(session_id, &ran, &now())?;
        Ok(())
    }

    /// Reads one thing from the host's live capabilities, under the lock.
    fn with_live<T>(&self, host_id: &str, f: impl FnOnce(&Capabilities) -> T) -> Option<T> {
        self.live
            .lock()
            .unwrap()
            .hosts
            .get(host_id)
            .and_then(|link| link.capabilities.as_ref())
            .map(f)
    }

    /// Whether the host's link says it checks every connection (135d), as
    /// that link has itself reported: what a new link carried over says
    /// nothing until then (135-2 as-built 4).
    pub fn host_verified(&self, host_id: &str) -> bool {
        self.live
            .lock()
            .unwrap()
            .hosts
            .get(host_id)
            .filter(|link| link.reported)
            .and_then(|link| link.capabilities.as_ref())
            .is_some_and(|caps| caps.identity.verified())
    }

    /// Whether the host's session isolation (136j, IG-7) is `verified` as
    /// its live link says it now; fail closed. Never the stored copy, nor
    /// what a new link carried over before it said anything itself.
    pub fn host_isolated(&self, host_id: &str) -> bool {
        self.live
            .lock()
            .unwrap()
            .hosts
            .get(host_id)
            .filter(|link| link.reported)
            .and_then(|link| link.capabilities.as_ref())
            .is_some_and(|caps| caps.isolation.verified())
    }

    /// Test-only: the host sends an inventory as a sandbox host does once
    /// its self-test passed (`isolation: verified`, set to `per-session`,
    /// child workspaces), through the same path a real one takes.
    #[cfg(test)]
    pub fn verify_isolation_for_tests(&self, host_id: &str) {
        let caps = self.host_live(host_id).capabilities;
        if let Some(mut caps) = caps {
            caps.isolation = Isolation {
                state: IDENTITY_VERIFIED.into(),
                mechanism: Some("systemd_units".into()),
                reason: None,
            };
            caps.execution = Some(Execution {
                account: Some("storm-runtime".into()),
                isolation: "per-session".into(),
            });
            caps.child_workspaces = true;
            self.inventory(host_id, caps).unwrap();
        }
    }

    /// Test-only: the host's inventory names each child's own directory, as
    /// a host does once it has made it (134-5), so WS-9 sees them apart.
    #[cfg(test)]
    pub fn report_children_for_tests(&self, host_id: &str) {
        let children: Vec<String> = self
            .store
            .lock()
            .unwrap()
            .for_host(host_id)
            .unwrap()
            .into_iter()
            .map(|r| r.workspace)
            .filter(|w| w.starts_with("children/"))
            .collect();
        if let Some(mut caps) = self.host_live(host_id).capabilities {
            for w in children {
                caps.workspace_paths
                    .insert(w.clone(), format!("/var/{w}/workspace"));
            }
            self.inventory(host_id, caps).unwrap();
        }
    }

    /// Where a session's work began: its own workspace, or for a spawned
    /// child, whose own is no listed workspace, its parent's (134-5). A
    /// resumed child (C7) is a new top-level session there.
    pub fn origin_workspace(&self, session_id: &str) -> AgentResult<String> {
        Ok(origin_workspace(&self.store.lock().unwrap(), session_id)?)
    }

    /// C0 (151 N6): the host's live link has said who its processes run as,
    /// and a host set to isolate has its isolation verified. Identity is
    /// disclosure, not a gate (R1.1). The refusal names the first that fails.
    pub fn spawn_gate(&self, host_id: &str) -> std::result::Result<(), &'static str> {
        let execution = self
            .live
            .lock()
            .unwrap()
            .hosts
            .get(host_id)
            .filter(|link| link.reported)
            .and_then(|link| link.capabilities.as_ref())
            .and_then(|caps| caps.execution.clone());
        let Some(execution) = execution else {
            return Err("host_too_old");
        };
        // Anything but `off` is read as isolating: fail closed.
        if execution.isolation != ISOLATION_OFF && !self.host_isolated(host_id) {
            return Err("isolation_unverified");
        }
        Ok(())
    }

    /// Whether a session is offered the spawn tools now: its switch is on
    /// and C0 holds. Checked on every call, never cached.
    pub fn spawn_offered(&self, session_id: &str) -> bool {
        let (record, on) = {
            let store = self.store.lock().unwrap();
            (
                store.get(session_id).ok().flatten(),
                store.spawn_enabled(session_id).unwrap_or(false),
            )
        };
        on && record.is_some_and(|r| !r.is_ended() && self.spawn_gate(&r.host_id).is_ok())
    }

    pub fn spawn_launched(&self, session_id: &str) -> bool {
        self.store
            .lock()
            .unwrap()
            .spawn_launched(session_id)
            .unwrap_or(false)
    }

    /// Whether a session launched with the switch on has it off now, so a
    /// spawn tool call can say how to turn it back on (141e).
    pub fn spawn_turned_off(&self, session_id: &str) -> bool {
        let store = self.store.lock().unwrap();
        store.spawn_launched(session_id).unwrap_or(false)
            && !store.spawn_enabled(session_id).unwrap_or(true)
    }

    #[cfg(test)]
    pub fn spawn_enabled(&self, session_id: &str) -> AgentResult<bool> {
        Ok(self.store.lock().unwrap().spawn_enabled(session_id)?)
    }

    /// Why turning a session's switch on would be refused now, in 134-2's
    /// order, or `None` when it would not. A shared workspace is not a
    /// reason (decision 141a): the approval card says so instead.
    fn enable_refusal(&self, r: &SessionRecord, store: &Store) -> Result<Option<&'static str>> {
        if r.is_ended() {
            return Ok(Some("session_not_live"));
        }
        if !SPAWN_PROVIDERS.contains(&r.provider.as_str()) {
            return Ok(Some("provider_cannot_spawn"));
        }
        if let Err(code) = self.spawn_gate(&r.host_id) {
            return Ok(Some(code));
        }
        if !store.spawn_launched(&r.id)? {
            return Ok(Some("launched_without_spawn"));
        }
        Ok(None)
    }

    /// The spawn switch as a session's view shows it (134-10): only where
    /// C0 holds on its host now, or the switch is already on, so a person
    /// can still turn it off after a downgrade. Elsewhere `None`: a host
    /// that cannot offer spawning shows nothing of it.
    pub fn spawn_view(&self, r: &SessionRecord) -> Result<Option<SpawnView>> {
        let store = self.store.lock().unwrap();
        let enabled = store.spawn_enabled(&r.id)?;
        if !enabled && self.spawn_gate(&r.host_id).is_err() {
            return Ok(None);
        }
        // A switch turned on before 141e is not refused for how it launched.
        let refused = self
            .enable_refusal(r, &store)?
            .filter(|code| !(enabled && *code == "launched_without_spawn"));
        Ok(Some(SpawnView {
            enabled,
            launched_on: store.spawn_launched(&r.id)?,
            children_write: store.children_write(&r.id)?,
            refused,
        }))
    }

    /// A person turns a session's spawn switch on or off (134c, B1, B2).
    /// Off always succeeds and stops the session's next act at once. On
    /// needs a live session of a spawning adapter launched with it on, and
    /// C0; otherwise the inner error is the refusal's code.
    pub fn set_spawn(
        &self,
        session_id: &str,
        enabled: bool,
        device: Option<&str>,
    ) -> AgentResult<std::result::Result<SpawnChange, &'static str>> {
        let r = self.get(session_id)?;
        let mut store = self.store.lock().unwrap();
        let was = store.spawn_enabled(session_id)?;
        if enabled && let Some(code) = self.enable_refusal(&r, &store)? {
            return Ok(Err(code));
        }
        store.set_spawn(session_id, enabled, device, &now())?;
        Ok(Ok(SpawnChange {
            session: r,
            was,
            enabled,
        }))
    }

    /// The host's bridge identity (135d) or session isolation (136j) for
    /// its views: what its link says now, else what it last said; `None`
    /// for a host not heard from since that label was recorded.
    pub fn host_label(&self, kind: HostLabel, host_id: &str) -> Result<Option<Identity>> {
        let live = self.with_live(host_id, |caps| match kind {
            HostLabel::Identity => caps.identity.clone(),
            HostLabel::Isolation => caps.isolation.clone(),
        });
        if live.is_some() {
            return Ok(live);
        }
        self.store.lock().unwrap().host_label(kind, host_id)
    }

    // ---- agent installs (decision 133) ----------------------------------

    /// Fails jobs their hosts went silent on and forgets old ones. Returns
    /// the jobs it failed, for their audit rows.
    pub fn prune_agent_jobs(&self) -> Vec<jobs::Finished> {
        self.jobs
            .lock()
            .unwrap()
            .prune(std::time::Instant::now(), &now())
    }

    /// Starts an install, update or removal the owner asked for, and sends it
    /// to the host. Each refusal is a stable code.
    pub fn start_agent_job(
        &self,
        host_id: &str,
        agent: &str,
        op: &str,
        user_id: &str,
    ) -> AgentResult<jobs::AgentJob> {
        if !jobs::INSTALLABLE.contains(&agent) {
            return Err(AgentError::BadRequest("unknown_agent".into()));
        }
        if !jobs::OPS.contains(&op) {
            return Err(AgentError::BadRequest("unknown_op".into()));
        }
        let caps = self
            .host_live(host_id)
            .capabilities
            .ok_or(AgentError::HostOffline)?;
        if !caps.agent_install {
            return Err(AgentError::Conflict("host_too_old".into()));
        }
        let cap = caps.providers.iter().find(|p| p.id == agent);
        if op == "remove" {
            if cap.and_then(|c| c.source.as_deref()) != Some("storm") {
                return Err(AgentError::Conflict("not_managed".into()));
            }
            let in_use = self
                .store
                .lock()
                .unwrap()
                .for_host(host_id)?
                .iter()
                .any(|r| r.provider == agent && !r.is_ended());
            if in_use {
                return Err(AgentError::Conflict("agent_in_use".into()));
            }
        } else if let Some(c) = cap
            && c.installable == Some(false)
        {
            // The host's reason, if it is one we know; never its free text.
            let code = c
                .install_blocked
                .as_deref()
                .filter(|b| jobs::BLOCKED.contains(b))
                .unwrap_or("install_blocked");
            return Err(AgentError::Conflict(code.into()));
        }
        let job = self
            .jobs
            .lock()
            .unwrap()
            .admit(
                jobs::NewJob {
                    host_id,
                    agent,
                    op,
                    auto: false,
                    user_id: Some(user_id),
                    state: jobs::JobState::Queued,
                },
                &now(),
            )
            .map_err(|code| AgentError::Conflict(code.into()))?;
        let command = Command::AgentInstall {
            job: job.id.clone(),
            agent: agent.into(),
            op: op.into(),
        };
        if let Err(e) = self.send(host_id, command) {
            self.jobs.lock().unwrap().remove(&job.id);
            return Err(e);
        }
        Ok(job)
    }

    /// A host starting an update of its own (decision 133-5): it is already
    /// running, so nothing is sent.
    pub fn start_auto_job(
        &self,
        host_id: &str,
        agent: &str,
        op: &str,
    ) -> AgentResult<jobs::AgentJob> {
        if !jobs::INSTALLABLE.contains(&agent) {
            return Err(AgentError::BadRequest("unknown_agent".into()));
        }
        if op != "update" {
            return Err(AgentError::BadRequest("auto_update_only".into()));
        }
        self.jobs
            .lock()
            .unwrap()
            .admit(
                jobs::NewJob {
                    host_id,
                    agent,
                    op,
                    auto: true,
                    user_id: None,
                    state: jobs::JobState::Running,
                },
                &now(),
            )
            .map_err(|code| AgentError::Conflict(code.into()))
    }

    /// A job on `host_id`. Another host's job is not found.
    pub fn agent_job(&self, host_id: &str, id: &str) -> AgentResult<jobs::AgentJob> {
        self.jobs
            .lock()
            .unwrap()
            .get(host_id, id)
            .ok_or(AgentError::NotFound("no such job"))
    }

    /// A host's report on its own job. Returns the job when this report
    /// finished it.
    pub fn report_agent_job(
        &self,
        host_id: &str,
        id: &str,
        report: jobs::Report,
    ) -> AgentResult<Option<jobs::Finished>> {
        self.jobs
            .lock()
            .unwrap()
            .report(host_id, id, report, &now())
            .ok_or(AgentError::NotFound("no such job"))
    }

    fn owned_by(&self, host_id: &str, session_id: &str) -> AgentResult<SessionRecord> {
        let r = self
            .store
            .lock()
            .unwrap()
            .get(session_id)?
            .ok_or(AgentError::NotFound("no such session"))?;
        // A host may post only for sessions on itself (freeze §11.5).
        if r.host_id != host_id {
            return Err(AgentError::NotYours);
        }
        Ok(r)
    }

    /// Output from a host, at `offset`.
    pub fn host_output(
        &self,
        host_id: &str,
        session_id: &str,
        offset: u64,
        bytes: &[u8],
    ) -> AgentResult<()> {
        let mut r = self.owned_by(host_id, session_id)?;
        {
            let mut live = self.live.lock().unwrap();
            let s = live
                .sessions
                .entry(session_id.to_string())
                .or_insert_with(SessionLive::new);
            s.cache.insert(offset, bytes);
            s.bump(&self.changes);
        }
        // Throttled: one activity write per second is plenty for a list view.
        let stamp = now();
        if r.last_activity.as_deref().map(|l| &l[..19.min(l.len())]) != Some(&stamp[..19]) {
            r.last_activity = Some(stamp);
            self.update_record(&r, events::HOST_PROCESS)?;
        }
        Ok(())
    }

    /// A status change from a host. Returns an audit row per terminal
    /// notice the report carried (161-5), metadata only, for
    /// `ops::runtime_status` to record.
    pub fn host_status(
        &self,
        host_id: &str,
        session_id: &str,
        report: &StatusReport,
    ) -> AgentResult<Vec<notifications::TerminalNoticeAudit>> {
        let mut r = self.owned_by(host_id, session_id)?;
        self.start_acknowledged(session_id);
        if r.is_ended() {
            // An ending is final; a late duplicate changes nothing. A host
            // that runs it anyway took a start Storm gave up on: a host
            // about to start it drops it, one that started it ends it.
            match report.status.as_str() {
                "starting" => return Err(AgentError::Conflict(START_UNWANTED.into())),
                "running" => self.end_unwanted(host_id, &r),
                _ => {}
            }
            return Ok(Vec::new());
        }
        // 145e: `parked` only answers Storm's own `park`; anything else that
        // says it is a stop.
        let unasked;
        let report = if report.status == "parked" && !self.take_parking(session_id) {
            unasked = StatusReport {
                status: "stopped".into(),
                ..report.clone()
            };
            &unasked
        } else {
            report
        };
        let before = r.status.clone();
        apply_report(&mut r, report)?;
        if let Some(reason) = self.storm_stop(&r)? {
            // Storm stopped it for a cascade (L-4, LT-1, LT-13).
            r.status = "stopped".into();
            r.end_reason = Some(reason);
        }
        if r.status != before || r.is_ended() {
            tracing::info!(
                host = host_id,
                session = session_id,
                status = %r.status,
                end_reason = r.end_reason.as_deref(),
                "session status"
            );
        }
        self.record_report(&r, report)?;
        self.forget_stop(&r);
        if report.mcp_skipped.is_some() || report.mcp_plugin_local.is_some() {
            self.record_mcp_notice(session_id, report)?;
        }
        if let Some(made) = &report.child_workspace {
            self.record_child_workspace(session_id, made)?;
        }
        if r.status == "running" && before != "running" {
            self.record_ran_as(host_id, session_id)?;
        }
        self.bump(session_id);
        let audits = if report.terminal_notice.is_some() || report.terminal_notice_dropped.is_some()
        {
            self.record_terminal_notices(
                &r,
                report.terminal_notice.as_deref().unwrap_or(&[]),
                report.terminal_notice_dropped.unwrap_or(0),
            )?
        } else {
            Vec::new()
        };
        Ok(audits)
    }

    /// A child's workspace as its host made it, kept once. Only a session
    /// with a parent has one; anything else, or anything malformed, is
    /// dropped.
    fn record_child_workspace(&self, session_id: &str, made: &ChildWorkspace) -> AgentResult<()> {
        let store = self.store.lock().unwrap();
        if store.lineage(session_id)?.parent_session.is_none() || !made.valid() {
            tracing::warn!(session = session_id, "a child workspace report was dropped");
            return Ok(());
        }
        store.record_child_workspace(session_id, made, &now())?;
        Ok(())
    }

    pub fn child_workspace_of(&self, session_id: &str) -> Result<Option<ChildWorkspace>> {
        self.store.lock().unwrap().child_workspace(session_id)
    }

    /// Counts a review of `session_id`'s work (153d), from the host's own
    /// export: a clone's commits, or a scratch directory's files.
    pub fn record_child_review(&self, session_id: &str, export: &serde_json::Value) -> Result<()> {
        let Some((commits, items)) = review_counts(export) else {
            return Ok(());
        };
        self.store
            .lock()
            .unwrap()
            .record_child_review(session_id, commits, items, &now())
    }

    /// `session_id`'s work was taken (153d): `applied` or `deleted`.
    pub fn record_child_taken(&self, session_id: &str, taken: &str) -> Result<()> {
        self.store
            .lock()
            .unwrap()
            .record_child_taken(session_id, taken, &now())
    }

    /// Whether an ended child has work to take, and a clone's commits when a
    /// review counted them (153d). `None` for a session that is not a child
    /// with its own workspace. Storm knows of Apply and delete only through
    /// itself, and of commits only from a person's last review: the host is
    /// never asked here.
    pub fn work_to_take(&self, r: &SessionRecord) -> Result<(Option<bool>, Option<i64>)> {
        let store = self.store.lock().unwrap();
        if store.lineage(&r.id)?.parent_session.is_none() || !store::spawn::has_own_workspace(r) {
            return Ok((None, None));
        }
        if !r.is_ended() || store.child_workspace(&r.id)?.is_none() {
            return Ok((Some(false), None));
        }
        let state = store.child_work(&r.id)?;
        match state {
            Some(s) if s.taken.is_some() || s.items == Some(0) => Ok((Some(false), None)),
            Some(s) => Ok((Some(true), s.commits)),
            None => Ok((Some(true), None)),
        }
    }

    /// The host's word on what the session will not have (131a): bounded, so
    /// a host cannot grow a session's row without limit.
    fn record_mcp_notice(&self, session_id: &str, report: &StatusReport) -> AgentResult<()> {
        let text = |s: &str| s.chars().take(256).collect::<String>();
        let skipped: Vec<SkippedServer> = report
            .mcp_skipped
            .iter()
            .flatten()
            .take(MCP_NOTICE_MAX)
            .map(|s| SkippedServer {
                name: text(&s.name),
                source: text(&s.source),
                reason: text(&s.reason),
            })
            .collect();
        let local: Vec<String> = report
            .mcp_plugin_local
            .iter()
            .flatten()
            .take(MCP_NOTICE_MAX)
            .map(|s| text(s))
            .collect();
        self.store.lock().unwrap().record_mcp_notice(
            session_id,
            &serde_json::to_string(&skipped).map_err(anyhow::Error::from)?,
            &serde_json::to_string(&local).map_err(anyhow::Error::from)?,
            &now(),
        )?;
        Ok(())
    }

    /// What the session's host said it would not have, and the plugins'
    /// local servers it runs (131a); empty for a session from an older host.
    pub fn mcp_notice_of(&self, session_id: &str) -> Result<(Vec<SkippedServer>, Vec<String>)> {
        let Some((skipped, local)) = self.store.lock().unwrap().mcp_notice(session_id)? else {
            return Ok(Default::default());
        };
        Ok((
            serde_json::from_str(&skipped).unwrap_or_default(),
            serde_json::from_str(&local).unwrap_or_default(),
        ))
    }

    // ---- what clients do -------------------------------------------------

    /// Launches a session (freeze §6, §11.1). Returns the record, which
    /// carries any `provider_fallback`.
    pub fn launch(
        &self,
        owner: &str,
        req: Launch,
        meta: LaunchMeta,
        offered_grants: Vec<McpGrant>,
    ) -> AgentResult<(SessionRecord, LaunchRecord, McpOutcome, CredentialOutcome)> {
        if req.interaction != "terminal" {
            return Err(AgentError::BadRequest(
                "V1 offers the terminal interaction only".into(),
            ));
        }
        if req.terminal.cols == 0 || req.terminal.rows == 0 {
            return Err(AgentError::BadRequest(
                "a terminal has at least one cell".into(),
            ));
        }
        let typed_input = req.typed_input.clone().filter(|t| !t.is_empty());
        if let Some(text) = &typed_input {
            if req.provider.as_deref() != Some(typed::PROVIDER) || req.resume_of.is_some() {
                return Err(AgentError::BadRequest(
                    "typed_input_shell_only: only a new Shell starts with a command typed in"
                        .into(),
                ));
            }
            typed::check(text).map_err(AgentError::BadRequest)?;
        }
        let caps = {
            let live = self.live.lock().unwrap();
            let link = live
                .hosts
                .get(&req.host_id)
                .ok_or(AgentError::HostOffline)?;
            link.capabilities.clone().ok_or(AgentError::HostOffline)?
        };
        if !caps.workspaces.iter().any(|w| w == &req.workspace) {
            return Err(AgentError::BadRequest(format!(
                "the host has no workspace “{}”",
                req.workspace
            )));
        }
        // A parked child has no process (145e).
        let (live_on_host, max_sessions) = {
            let store = self.store.lock().unwrap();
            let live = store
                .for_host(&req.host_id)?
                .iter()
                .filter(|r| !r.is_ended() && r.status != "parked")
                .count();
            let limits = store.host_limits(&req.host_id)?;
            (live, limits.effective_sessions(caps.max_sessions))
        };
        if max_sessions > 0 && live_on_host >= max_sessions as usize {
            return Err(AgentError::TooManySessions);
        }
        if typed_input.is_some() && !caps.typed_input {
            return Err(AgentError::Conflict(
                "host_cannot_type: this host's runtime can't type a command in — update \
                 storm-runtime"
                    .into(),
            ));
        }

        let resume = match &req.resume_of {
            Some(old) => Some(self.resumable(owner, old, &req, &caps)?),
            None => None,
        };
        // A resume starts where its session did (151 N6), or not at all.
        let cwd = match resume.as_ref() {
            Some((old, _)) => self.store.lock().unwrap().launch(old)?.and_then(|l| l.cwd),
            None => None,
        };
        if let Some(cwd) = &cwd
            && store::spawn::cwd_workspace(cwd, &caps.listed_workspace_paths()).is_none()
        {
            return Err(AgentError::Conflict(
                "working directory no longer exists".into(),
            ));
        }
        let requested = req
            .provider
            .clone()
            .unwrap_or_else(|| self.default_provider());
        let offered = |id: &str| {
            caps.providers
                .iter()
                .find(|p| {
                    p.id == id && p.available && p.interactions.iter().any(|i| i == "terminal")
                })
                .cloned()
        };
        let (provider, fallback) = match offered(&requested) {
            Some(p) => (p, None),
            // Typed into a Shell or into nothing, never into an agent.
            None if typed_input.is_some() => {
                return Err(AgentError::Conflict(
                    "shell_unavailable: the host offers no Shell".into(),
                ));
            }
            // A conversation reopens in its own agent or not at all.
            None if resume.is_some() => {
                return Err(AgentError::Conflict(format!(
                    "{requested} is no longer available on the host"
                )));
            }
            None => {
                let p = FALLBACK_ORDER
                    .iter()
                    .find_map(|id| offered(id))
                    .ok_or(AgentError::NoProvider)?;
                let fallback = Fallback {
                    requested: requested.clone(),
                    used: p.id.clone(),
                    reason: "not_installed".into(),
                };
                (p, Some(fallback))
            }
        };

        let record = SessionRecord {
            id: crate::auth::identity::random_id("ags_"),
            owner_user_id: owner.to_string(),
            host_id: req.host_id.clone(),
            workspace: req.workspace.clone(),
            provider: provider.id.clone(),
            provider_kind: provider.kind.clone(),
            interaction: "terminal".into(),
            provider_fallback: fallback,
            status: "creating".into(),
            end_reason: None,
            signal: None,
            exit_code: None,
            created_at: now(),
            started_at: None,
            ended_at: None,
            last_activity: None,
            egress: "host".into(),
            cols: req.terminal.cols,
            rows: req.terminal.rows,
            title: None,
            activity: None,
            // Known at once, so a second resume of it is refused before the
            // host has reported anything.
            harness_session: resume.as_ref().map(|(_, id)| id.clone()),
            resumed_from: resume.as_ref().map(|(old, _)| old.clone()),
        };
        // The grants (spec §6): none for `shell` (G-D9), none for a provider
        // the host cannot confine to its own servers (130a), none for a host
        // that cannot bridge, and otherwise everything the caller offered.
        // Written before `start` goes out.
        let outcome = if provider.id == "shell" {
            McpOutcome::Shell
        } else if provider.mcp == Some(false) {
            McpOutcome::Unsupported
        } else if !caps.mcp_bridge {
            McpOutcome::OldHost
        } else {
            McpOutcome::Granted(offered_grants)
        };
        let grants = match &outcome {
            McpOutcome::Granted(g) => g.clone(),
            _ => Vec::new(),
        };
        let reads_storm = grants
            .iter()
            .any(|g| g.id == crate::gateway::connections::BUILTIN_ID);
        let credential = credential::decide(&provider.id, meta.provider_credential, &caps);
        // 141e: the CLI lists its tools once, at start, so only a session
        // that could be offered them then is launched with the switch on.
        let may_spawn = reads_storm
            && SPAWN_PROVIDERS.contains(&provider.id.as_str())
            && self.spawn_gate(&req.host_id).is_ok();
        // A resume never turns on more than its predecessor launched with.
        if let Some((old, _)) = resume.as_ref()
            && req.spawn
            && !self.store.lock().unwrap().spawn_launched(old)?
        {
            return Err(AgentError::Conflict("spawn_unavailable".into()));
        }
        let spawn = req.spawn;
        if spawn && !may_spawn {
            return Err(AgentError::Conflict("spawn_unavailable".into()));
        }
        let write_vault_id = meta.write_vault_id.clone().filter(|_| reads_storm);
        // Q3: a resume keeps its predecessor's; otherwise the launch's own
        // flag, else the account's "New sessions can notify you" default.
        // Never offered without Storm, same as every other agent-only tool.
        let notify = match resume.as_ref() {
            Some((old, _)) => self.store.lock().unwrap().notify_enabled(old)?,
            None => req.notify.unwrap_or_else(|| {
                self.notification_prefs()
                    .map_or(true, |p| p.agent_default_on)
            }),
        } && reads_storm;
        let children_write = match resume.as_ref() {
            Some((old, _)) => {
                self.store.lock().unwrap().children_write(old)? && spawn && write_vault_id.is_some()
            }
            None => req.children_write,
        };
        if children_write && (!spawn || write_vault_id.is_none()) {
            return Err(AgentError::Conflict("children_write_unavailable".into()));
        }
        let model = match resume.as_ref() {
            Some((old, _)) => self
                .store
                .lock()
                .unwrap()
                .launch(old)?
                .and_then(|l| l.model)
                .filter(|m| model::check(&provider.id, m).is_ok()),
            None => req.model.clone().filter(|m| !m.is_empty()),
        };
        if let Some(m) = &model
            && let Err(sentence) = model::check(&provider.id, m)
        {
            return Err(AgentError::BadRequest(format!(
                "model_unavailable: {sentence}"
            )));
        }
        let permission_mode = match resume.as_ref() {
            Some((old, _)) => self
                .store
                .lock()
                .unwrap()
                .launch(old)?
                .and_then(|l| l.permission_mode)
                .filter(|m| permission::check(&provider.id, m).is_ok()),
            None => req
                .permission_mode
                .as_deref()
                .filter(|m| !m.is_empty())
                .and_then(permission::stored),
        };
        if let Some(m) = &permission_mode
            && let Err(sentence) = permission::check(&provider.id, m)
        {
            return Err(AgentError::BadRequest(format!(
                "permission_mode_unavailable: {sentence}"
            )));
        }
        let launch = {
            let mut store = self.store.lock().unwrap();
            // Checked under the same lock as the writes below, so the crew
            // cannot be deleted between the check and the join.
            if let Some(CrewJoin::Existing(id)) = &meta.crew
                && store.crew(id)?.is_none()
            {
                return Err(AgentError::NotFound("no such crew"));
            }
            let launch = LaunchRecord {
                session_id: record.id.clone(),
                name: session_name(
                    meta.context.as_ref().map(|c| c.title.as_str()),
                    &record.workspace,
                    &store.live_names()?,
                ),
                context: meta.context,
                // A session that cannot reach Storm has nothing to write with,
                // and cannot read a role note (138g).
                write_vault_id,
                role: meta.role.filter(|_| reads_storm),
                model: model.clone(),
                permission_mode: permission_mode.clone(),
                cwd: cwd.clone(),
            };
            store.insert(&record)?;
            store.insert_grants(
                &record.id,
                launch.write_vault_id.is_some(),
                &grants,
                &record.created_at,
            )?;
            store.insert_launch(&launch, &record.created_at)?;
            store.set_notify(
                &record.id,
                notify,
                meta.device.as_deref(),
                &record.created_at,
            )?;
            if spawn {
                store.record_spawn_launch(
                    &record.id,
                    children_write,
                    meta.device.as_deref(),
                    &record.created_at,
                )?;
            }
            let integrations: Vec<store::SessionIntegration> = grants
                .iter()
                .filter(|g| g.id != crate::gateway::connections::BUILTIN_ID)
                .map(|g| store::SessionIntegration {
                    id: g.id.clone(),
                    slug: g.slug.clone(),
                    display_name: meta
                        .integration_names
                        .get(&g.id)
                        .cloned()
                        .unwrap_or_else(|| g.slug.clone()),
                })
                .collect();
            store.insert_integrations(&record.id, &integrations)?;
            if let Some(label) = &meta.label {
                store.set_role(&record.id, Some(label), &record.created_at)?;
            }
            match meta.crew {
                Some(CrewJoin::Existing(id)) => {
                    store.move_session(&record.id, Some(&id), None)?;
                }
                Some(CrewJoin::New { name, color }) => {
                    let crew = Crew {
                        id: crate::auth::identity::random_id("crw_"),
                        name,
                        color,
                        order: 0,
                    };
                    store.create_crew(
                        &crew,
                        owner,
                        std::slice::from_ref(&record.id),
                        &record.created_at,
                    )?;
                }
                Some(CrewJoin::After(old)) => {
                    if let Some(m) = store.membership(&old)? {
                        let members = store.members(&m.id)?;
                        let old = store::crew_root(&store.conn, &old)?;
                        let before = members
                            .iter()
                            .position(|s| *s == old)
                            .and_then(|at| members.get(at + 1))
                            .cloned();
                        store.move_session(&record.id, Some(&m.id), before.as_deref())?;
                    }
                }
                None => {}
            }
            launch
        };
        let brightness = TerminalBrightness::parse(req.terminal_brightness.as_deref());
        let ssh_credentials = self.start_credentials(&record.id, &req.host_id, &caps);
        let mut session_live = SessionLive::new();
        session_live.credential = credential.kind();
        session_live.terminal_brightness = brightness;
        self.live
            .lock()
            .unwrap()
            .sessions
            .insert(record.id.clone(), session_live);

        let sent = self.send(
            &req.host_id,
            Command::Start {
                session: record.id.clone(),
                workspace: record.workspace.clone(),
                provider: record.provider.clone(),
                interaction: "terminal".into(),
                terminal: req.terminal,
                mcp: grants,
                // `launch.role` is only set for a session that reads Storm.
                context: reads_storm && (launch.context.is_some() || launch.role.is_some()),
                resumed_from: resume.as_ref().map(|(old, _)| old.clone()),
                resume: resume.map(|(_, id)| id),
                provider_credential: credential.kind().map(Into::into),
                model,
                permission_mode,
                spawn,
                child_of: None,
                cwd,
                typed_input,
                terminal_brightness: brightness,
                credentials: ssh_credentials,
            },
        );
        let mut record = record;
        match sent {
            Ok(()) => record.status = "starting".into(),
            Err(_) => {
                record.status = "failed".into();
                record.end_reason = Some("start_failure".into());
                record.ended_at = Some(now());
            }
        }
        self.update_record(&record, events::STORM)?;
        self.bump(&record.id);
        Ok((record, launch, outcome, credential))
    }

    /// The credential kind a session's `start` named, while the server still
    /// holds it in memory (decision 124). Lost on a restart, which fails the
    /// pull closed.
    pub fn set_ssh_scope(&self, scope: SshScope) {
        *self.ssh_scope.lock().unwrap() = Some(scope);
    }

    pub fn set_http_scope(&self, scope: HttpScope) {
        *self.http_scope.lock().unwrap() = Some(scope);
    }

    /// The `start`'s credentials field: set only for a host that says it can
    /// serve a kind, when one is in scope for the session. The session's
    /// record must exist already.
    pub(crate) fn start_credentials(
        &self,
        session_id: &str,
        host_id: &str,
        caps: &Capabilities,
    ) -> Option<StartCredentials> {
        let has = |kind: &str| caps.credentials.iter().any(|k| k == kind);
        let ssh = has("ssh")
            && self
                .ssh_scope
                .lock()
                .unwrap()
                .clone()
                .is_some_and(|scope| scope(session_id, host_id));
        let mut http = if has("http") {
            let scope = self.http_scope.lock().unwrap().clone();
            scope.map_or_else(Vec::new, |scope| scope(session_id, host_id))
        } else {
            Vec::new()
        };
        http.truncate(MAX_HTTP_NAMES);
        (ssh || !http.is_empty()).then_some(StartCredentials { ssh, http })
    }

    pub fn requested_credential(&self, session_id: &str) -> Option<&'static str> {
        self.live
            .lock()
            .unwrap()
            .sessions
            .get(session_id)
            .and_then(|s| s.credential)
    }

    /// Checks that `old` can be reopened by this launch, and returns it with
    /// the agent's id for its conversation.
    fn resumable(
        &self,
        owner: &str,
        old: &str,
        req: &Launch,
        caps: &Capabilities,
    ) -> AgentResult<(String, String)> {
        let store = self.store.lock().unwrap();
        let r = store
            .get(old)?
            .filter(|r| r.owner_user_id == owner)
            .ok_or(AgentError::NotFound("no such session"))?;
        if !r.is_ended() {
            return Err(AgentError::Conflict("the session is still running".into()));
        }
        let Some(id) = r.harness_session.clone() else {
            return Err(AgentError::Conflict(
                "this session has no conversation to resume".into(),
            ));
        };
        if req.host_id != r.host_id
            || req.workspace != origin_workspace(&store, &r.id)?
            || req.provider.as_deref() != Some(r.provider.as_str())
        {
            return Err(AgentError::BadRequest(
                "a resume runs on its session's host, workspace and agent".into(),
            ));
        }
        if !caps.resume.contains(&r.provider) {
            return Err(AgentError::Conflict(
                "the host can't resume sessions — update storm-runtime".into(),
            ));
        }
        // Two terminals on one conversation would interleave its history.
        let open = store
            .for_host(&r.host_id)?
            .into_iter()
            .any(|s| !s.is_ended() && s.harness_session.as_deref() == Some(id.as_str()));
        if open {
            return Err(AgentError::Conflict(
                "this conversation is already open in another session".into(),
            ));
        }
        Ok((r.id, id))
    }

    /// The top of `session_id`'s spawn tree: itself when no agent started it.
    pub fn root_session(&self, session_id: &str) -> Result<String> {
        Ok(self.store.lock().unwrap().lineage(session_id)?.root_session)
    }

    pub fn launch_of(&self, session_id: &str) -> Result<Option<LaunchRecord>> {
        self.store.lock().unwrap().launch(session_id)
    }

    /// What a session was granted at launch, as it was named then.
    pub fn integrations_of(&self, session_id: &str) -> Result<Vec<store::SessionIntegration>> {
        self.store
            .lock()
            .unwrap()
            .integrations_of(session_id, crate::gateway::connections::BUILTIN_ID)
    }

    pub fn record_write(&self, write: &WriteRecord) -> Result<()> {
        self.store.lock().unwrap().record_write(write)
    }

    pub fn writes_of(&self, session_id: &str) -> Result<Vec<WriteRecord>> {
        self.store.lock().unwrap().writes_of(session_id)
    }

    pub fn write_count(&self, session_id: &str) -> Result<i64> {
        self.store.lock().unwrap().write_count(session_id)
    }

    pub fn latest_write(&self, vault_id: &str, note_id: &str) -> Result<Option<WriteRecord>> {
        self.store.lock().unwrap().latest_write(vault_id, note_id)
    }

    pub fn latest_writes(&self, vault_id: &str) -> Result<Vec<WriteRecord>> {
        self.store.lock().unwrap().latest_writes(vault_id)
    }

    // ---- the MCP Gateway's view (decision 81e) ---------------------------

    /// A live grant for `(session, connection)`: its slug and the session's
    /// vault-write flag. `None` is "not granted", including a revoked grant.
    pub fn grant(&self, session_id: &str, connection_id: &str) -> Result<Option<(String, bool)>> {
        self.store.lock().unwrap().grant(session_id, connection_id)
    }

    #[cfg(test)]
    pub fn grants_of(&self, session_id: &str) -> Result<Vec<McpGrant>> {
        self.store.lock().unwrap().grants_of(session_id)
    }

    /// Disconnecting a connection revokes its grants (§13); the rows stay.
    pub fn revoke_grants_for(&self, connection_id: &str) -> Result<usize> {
        self.store
            .lock()
            .unwrap()
            .revoke_grants_for(connection_id, &now())
    }

    /// Sends an unsolicited upstream message to a session's host (spec §9).
    /// At most once; an offline host simply misses it.
    pub fn mcp_message(&self, session_id: &str, connection: &str, message: serde_json::Value) {
        let Ok(Some(r)) = self.store.lock().unwrap().get(session_id) else {
            return;
        };
        if r.is_ended() {
            return;
        }
        let _ = self.send(
            &r.host_id,
            Command::McpMessage {
                session: r.id,
                connection: connection.to_string(),
                message,
            },
        );
    }

    pub fn get(&self, id: &str) -> AgentResult<SessionRecord> {
        #[cfg(test)]
        self.record_reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let r = self
            .store
            .lock()
            .unwrap()
            .get(id)?
            .ok_or(AgentError::NotFound("no such session"))?;
        Ok(self.with_activity(r))
    }

    pub fn list(&self) -> AgentResult<Vec<SessionRecord>> {
        let records = self.store.lock().unwrap().list()?;
        Ok(records.into_iter().map(|r| self.with_activity(r)).collect())
    }

    /// A host's report written back, with what its gated signals say and
    /// the events it makes, in one transaction (144a).
    fn record_report(&self, r: &SessionRecord, report: &StatusReport) -> AgentResult<()> {
        if let Some(answered) = TerminalBrightness::parse(report.terminal_answered.as_deref()) {
            self.live
                .lock()
                .unwrap()
                .sessions
                .entry(r.id.clone())
                .or_insert_with(SessionLive::new)
                .terminal_answered = Some(answered);
        }
        if let Some(scheme_report) = report.terminal_scheme_report {
            self.live
                .lock()
                .unwrap()
                .sessions
                .entry(r.id.clone())
                .or_insert_with(SessionLive::new)
                .terminal_scheme_report = Some(scheme_report);
        }
        let taken = self.take_signals(r, report);
        let ctx = events::EventCtx {
            source: events::HOST_PROCESS,
            live: taken.live,
            extra: taken.extra,
        };
        let just_ended = self.store.lock().unwrap().update_with(r, &ctx)?;
        if just_ended {
            // 161-2 F2: after the wake above, never delaying it.
            let store = self.store.lock().unwrap();
            notifications::forget_due_at_end(&store.conn, &r.id)?;
        }
        Ok(())
    }

    /// Activity is shown only while the session runs: an `unknown` session's
    /// last word may be stale.
    fn with_activity(&self, mut r: SessionRecord) -> SessionRecord {
        if r.status == "running" {
            r.activity = self
                .live
                .lock()
                .unwrap()
                .sessions
                .get(&r.id)
                .and_then(|s| s.activity.clone());
        }
        r
    }

    /// Live sessions per workspace on a host, for the shared-workspace warning.
    pub fn live_counts(&self, host_id: &str) -> AgentResult<HashMap<String, usize>> {
        let mut counts = HashMap::new();
        for r in self.store.lock().unwrap().for_host(host_id)? {
            if !r.is_ended() {
                *counts.entry(r.workspace).or_insert(0) += 1;
            }
        }
        Ok(counts)
    }

    fn live_record(&self, id: &str) -> AgentResult<SessionRecord> {
        let r = self.get(id)?;
        if r.is_ended() {
            return Err(AgentError::Conflict("the session has ended".into()));
        }
        if r.status == "parked" {
            return Err(AgentError::Conflict(
                "the session is parked: a message from the agent that started it resumes it".into(),
            ));
        }
        Ok(r)
    }

    /// Stages a pasted image on the session's host and answers with the path
    /// to paste (D15 AM46). At most once: a failure is never retried.
    pub async fn stage_image(
        &self,
        id: &str,
        content_type: Option<&str>,
        bytes: Vec<u8>,
    ) -> AgentResult<StagedImage> {
        if bytes.len() > images::MAX_IMAGE_BYTES {
            return Err(AgentError::TooLarge);
        }
        let ext = images::sniff(&bytes)
            .ok_or_else(|| AgentError::Unsupported("not a PNG, JPEG, GIF or WebP image".into()))?;
        if let Some(ct) = content_type
            && ct.trim_start().starts_with("image/")
            && !images::declared_matches(ct, ext)
        {
            return Err(AgentError::Unsupported(format!(
                "the bytes are {ext}, not {ct}"
            )));
        }
        let r = self.live_record(id)?;
        // An old host never answers `terminal.image`: say so now rather than
        // after IMAGE_DEADLINE. An offline host falls through to `send`.
        if let Some(caps) = self.host_live(&r.host_id).capabilities
            && !caps.stages_images()
        {
            return Err(AgentError::NoImages(caps.version));
        }
        let image = crate::auth::identity::random_id("img_");
        let (tx, rx) = tokio::sync::oneshot::channel();
        let command = Command::TerminalImage {
            session: r.id.clone(),
            image: image.clone(),
            size: bytes.len() as u64,
            blake3: blake3::hash(&bytes).to_hex().to_string(),
            ext: ext.into(),
        };
        let admitted = self.images.lock().unwrap().admit(
            image.clone(),
            images::Pending {
                session: r.id.clone(),
                host: r.host_id.clone(),
                bytes: std::sync::Arc::new(bytes),
                done: Some(tx),
            },
        );
        if !admitted {
            return Err(AgentError::Busy);
        }
        let outcome = match self.send(&r.host_id, command) {
            Ok(()) => tokio::time::timeout(IMAGE_DEADLINE, rx).await,
            Err(e) => {
                self.images.lock().unwrap().remove(&image);
                return Err(e);
            }
        };
        self.images.lock().unwrap().remove(&image);
        match outcome {
            Ok(Ok(Ok(path))) => Ok(StagedImage { image, path }),
            Ok(Ok(Err(reason))) => Err(AgentError::HostFailed(reason)),
            Ok(Err(_)) | Err(_) => Err(AgentError::Timeout),
        }
    }

    /// The bytes of an image a host was told to fetch, for that host only.
    pub fn image_bytes(
        &self,
        host_id: &str,
        session_id: &str,
        image: &str,
    ) -> AgentResult<std::sync::Arc<Vec<u8>>> {
        self.owned_by(host_id, session_id)?;
        let images = self.images.lock().unwrap();
        match images.get(image) {
            Some(p) if p.session == session_id && p.host == host_id => Ok(p.bytes.clone()),
            _ => Err(AgentError::NotFound("no such image")),
        }
    }

    /// A host's answer for an image: where it put it, or why it could not.
    pub fn image_staged(
        &self,
        host_id: &str,
        session_id: &str,
        image: &str,
        outcome: images::Outcome,
    ) -> AgentResult<()> {
        self.image_bytes(host_id, session_id, image)?;
        let outcome = outcome.and_then(|path| {
            let printable = !path.chars().any(char::is_control);
            (path.starts_with('/') && printable && path.len() <= 4096)
                .then_some(path)
                .ok_or_else(|| "the host answered an unusable path".to_string())
        });
        self.images.lock().unwrap().finish(image, outcome);
        Ok(())
    }

    /// One request to a host's isolation helper about its child workspaces
    /// (decision 137-3), and the helper's answer. A host that does not say
    /// it has child workspaces is never sent one.
    pub async fn child_workspace(
        &self,
        host_id: &str,
        op: ChildOp,
        child: Option<&str>,
        parent: Option<&str>,
        target: Option<&str>,
    ) -> AgentResult<serde_json::Value> {
        let live = self.host_live(host_id);
        if !live.online {
            return Err(AgentError::HostOffline);
        }
        if !live.capabilities.is_some_and(|c| c.child_workspaces) {
            return Err(AgentError::ChildRefused("isolation_off".into()));
        }
        let request = crate::auth::identity::random_id("cwr_");
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.children.lock().unwrap().insert(
            request.clone(),
            HostPending {
                host: host_id.to_string(),
                done: tx,
            },
        );
        let command = Command::ChildWorkspace {
            request: request.clone(),
            op: op.name().into(),
            child: child.map(str::to_string),
            parent: parent.map(str::to_string),
            target: target.map(str::to_string),
        };
        let outcome = match self.send(host_id, command) {
            Ok(()) => tokio::time::timeout(CHILD_DEADLINE, rx).await,
            Err(e) => {
                self.children.lock().unwrap().remove(&request);
                return Err(e);
            }
        };
        self.children.lock().unwrap().remove(&request);
        match outcome {
            Ok(Ok(Ok(answer))) => Ok(answer),
            Ok(Ok(Err(code))) => Err(AgentError::ChildRefused(code)),
            Ok(Err(_)) | Err(_) => Err(AgentError::ChildRefused("timeout".into())),
        }
    }

    /// A host's answer to its own `child.workspace` request, never
    /// another's.
    pub fn child_answered(
        &self,
        host_id: &str,
        request: &str,
        outcome: std::result::Result<serde_json::Value, String>,
    ) -> AgentResult<()> {
        let mut children = self.children.lock().unwrap();
        match children.get(request) {
            Some(p) if p.host == host_id => {}
            _ => return Err(AgentError::NotFound("no such request")),
        }
        if let Some(p) = children.remove(request) {
            let _ = p.done.send(outcome);
        }
        Ok(())
    }

    /// Asks a host to make a workspace (decision 141c) and waits for its
    /// answer: the name, once the host has reported it in an inventory.
    pub async fn create_workspace(
        &self,
        host_id: &str,
        name: &str,
        git: bool,
    ) -> AgentResult<String> {
        let live = self.host_live(host_id);
        if !live.online {
            return Err(AgentError::HostOffline);
        }
        if !live.capabilities.is_some_and(|c| c.workspace_create) {
            return Err(AgentError::WorkspaceRefused("old_host".into()));
        }
        let request = crate::auth::identity::random_id("wsr_");
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.new_workspaces.lock().unwrap().insert(
            request.clone(),
            HostPending {
                host: host_id.to_string(),
                done: tx,
            },
        );
        let command = Command::WorkspaceCreate {
            request: request.clone(),
            name: name.to_string(),
            git,
        };
        let outcome = match self.send(host_id, command) {
            Ok(()) => tokio::time::timeout(WORKSPACE_DEADLINE, rx).await,
            Err(e) => {
                self.new_workspaces.lock().unwrap().remove(&request);
                return Err(e);
            }
        };
        self.new_workspaces.lock().unwrap().remove(&request);
        match outcome {
            Ok(Ok(Ok(_))) => Ok(name.to_string()),
            Ok(Ok(Err(code))) => Err(AgentError::WorkspaceRefused(code)),
            Ok(Err(_)) | Err(_) => Err(AgentError::WorkspaceRefused("timeout".into())),
        }
    }

    /// A host's answer to its own `workspace.create`, never another's.
    pub fn workspace_created(
        &self,
        host_id: &str,
        request: &str,
        outcome: std::result::Result<serde_json::Value, String>,
    ) -> AgentResult<()> {
        let mut pending = self.new_workspaces.lock().unwrap();
        match pending.get(request) {
            Some(p) if p.host == host_id => {}
            _ => return Err(AgentError::NotFound("no such request")),
        }
        if let Some(p) = pending.remove(request) {
            let _ = p.done.send(outcome);
        }
        Ok(())
    }

    /// One host's live diagnostics bundle (decision 162-2, the feedback API
    /// contract's `gather_host_diags`): `diag` on its link, and its answer
    /// within `timeout`. Never sent to a host that does not say `diag` — an
    /// old host is never asked, and this returns the same error a timeout
    /// would, so a caller gathering several hosts in parallel treats both as
    /// `no_reply`.
    pub async fn host_diag(
        &self,
        host_id: &str,
        timeout: std::time::Duration,
    ) -> AgentResult<storm_diag::Diag> {
        let live = self.host_live(host_id);
        if !live.online {
            return Err(AgentError::HostOffline);
        }
        if !live.capabilities.as_ref().is_some_and(|c| c.diag) {
            return Err(AgentError::NotFound("diag_unsupported"));
        }
        let request_id = crate::auth::identity::random_id("dgr_");
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.diag_pending.lock().unwrap().insert(
            request_id.clone(),
            HostPending {
                host: host_id.to_string(),
                done: tx,
            },
        );
        let command = Command::Diag {
            request_id: request_id.clone(),
        };
        let outcome = match self.send(host_id, command) {
            Ok(()) => tokio::time::timeout(timeout, rx).await,
            Err(e) => {
                self.diag_pending.lock().unwrap().remove(&request_id);
                return Err(e);
            }
        };
        self.diag_pending.lock().unwrap().remove(&request_id);
        match outcome {
            Ok(Ok(Ok(value))) => {
                serde_json::from_value(value).map_err(|e| AgentError::Internal(e.into()))
            }
            Ok(Ok(Err(_))) | Ok(Err(_)) | Err(_) => Err(AgentError::Timeout),
        }
    }

    /// A host's answer to its own `diag` request, never another's. Late or
    /// unknown request ids (the timeout already fired, or the id is not
    /// this host's) are ignored, not an error that affects anything.
    pub fn diag_answered(
        &self,
        host_id: &str,
        request_id: &str,
        diag: serde_json::Value,
    ) -> AgentResult<()> {
        let mut pending = self.diag_pending.lock().unwrap();
        match pending.get(request_id) {
            Some(p) if p.host == host_id => {}
            _ => return Err(AgentError::NotFound("no such request")),
        }
        if let Some(p) = pending.remove(request_id) {
            let _ = p.done.send(Ok(diag));
        }
        Ok(())
    }

    /// Raw input. At most once: refused while the host is offline, never
    /// queued (freeze §11.3).
    pub fn input(&self, id: &str, bytes: &[u8]) -> AgentResult<()> {
        if bytes.len() > MAX_INPUT_BYTES {
            return Err(AgentError::BadRequest("input is at most 64 KiB".into()));
        }
        let r = self.live_record(id)?;
        use data_encoding::BASE64;
        self.send(
            &r.host_id,
            Command::Input {
                session: r.id,
                data: BASE64.encode(bytes),
            },
        )
    }

    /// The PTY follows the most recently active client (freeze §11.4).
    pub fn resize(&self, id: &str, size: TerminalSize) -> AgentResult<()> {
        if size.cols == 0 || size.rows == 0 {
            return Err(AgentError::BadRequest(
                "a terminal has at least one cell".into(),
            ));
        }
        let mut r = self.live_record(id)?;
        self.send(
            &r.host_id,
            Command::Resize {
                session: r.id.clone(),
                cols: size.cols,
                rows: size.rows,
            },
        )?;
        r.cols = size.cols;
        r.rows = size.rows;
        self.update_record(&r, events::STORM)?;
        self.bump(id);
        Ok(())
    }

    /// Test-only: a session outside any tree dismissed, and the crew it
    /// emptied (decision 138c).
    #[cfg(test)]
    pub fn dismiss(&self, id: &str) -> AgentResult<Option<Crew>> {
        Ok(self.dismiss_session(id, false)?.crews.into_iter().next())
    }

    // ---- crews and role labels (decision 138) ------------------------------
    //
    // Labels only: nothing here touches a grant, a host or how a session runs
    // (138a). Each method checks and writes under one lock of the store, so a
    // concurrent change cannot slip between the check and the write.

    pub fn crews(&self) -> Result<Vec<Crew>> {
        self.store.lock().unwrap().crews()
    }

    /// Test-only: a crew's stored rows, which hold only roots (145i).
    #[cfg(test)]
    pub fn stored_members_for_tests(&self, crew_id: &str) -> Vec<String> {
        self.store.lock().unwrap().members(crew_id).unwrap()
    }

    /// `agent.db`'s upgrades not yet audited (145i).
    pub fn unaudited_migrations(&self) -> Result<Vec<store::Migration>> {
        self.store.lock().unwrap().unaudited_migrations()
    }

    pub fn mark_migration_audited(&self, name: &str, now: &str) -> Result<()> {
        self.store.lock().unwrap().mark_migration_audited(name, now)
    }

    pub fn membership(&self, session_id: &str) -> Result<Option<Membership>> {
        self.store.lock().unwrap().membership(session_id)
    }

    pub fn role_of(&self, session_id: &str) -> Result<Option<RoleLabel>> {
        self.store.lock().unwrap().role_of(session_id)
    }

    /// A new crew, last in the list, holding `sessions` in that order. Returns
    /// it and any crews the move emptied.
    pub fn create_crew(
        &self,
        owner_user_id: &str,
        name: &str,
        color: &str,
        sessions: &[String],
    ) -> AgentResult<(Crew, Vec<Crew>)> {
        let mut store = self.store.lock().unwrap();
        let mut seen = std::collections::HashSet::new();
        for s in sessions {
            if !seen.insert(s.as_str()) {
                return Err(AgentError::BadRequest(format!("{s} is listed twice")));
            }
            if store.get(s)?.is_none() {
                return Err(AgentError::NotFound("no such session"));
            }
        }
        let crew = Crew {
            id: crate::auth::identity::random_id("crw_"),
            name: name.to_string(),
            color: color.to_string(),
            order: 0,
        };
        Ok(store.create_crew(&crew, owner_user_id, sessions, &now())?)
    }

    pub fn update_crew(
        &self,
        id: &str,
        name: Option<&str>,
        color: Option<&str>,
    ) -> AgentResult<Crew> {
        let store = self.store.lock().unwrap();
        if store.crew(id)?.is_none() {
            return Err(AgentError::NotFound("no such crew"));
        }
        store.update_crew(id, name, color)?;
        Ok(store.crew(id)?.expect("just updated"))
    }

    /// `ids` must name every crew exactly once.
    pub fn reorder_crews(&self, ids: &[String]) -> AgentResult<()> {
        let mut store = self.store.lock().unwrap();
        let all: Vec<String> = store.crews()?.into_iter().map(|c| c.id).collect();
        if !is_permutation(ids, &all) {
            return Err(AgentError::BadRequest(
                "the order must name every crew exactly once".into(),
            ));
        }
        Ok(store.reorder_crews(ids)?)
    }

    /// `sessions` must name every member of the crew exactly once.
    pub fn reorder_members(&self, crew_id: &str, sessions: &[String]) -> AgentResult<()> {
        let mut store = self.store.lock().unwrap();
        if store.crew(crew_id)?.is_none() {
            return Err(AgentError::NotFound("no such crew"));
        }
        if !is_permutation(sessions, &store.members(crew_id)?) {
            return Err(AgentError::BadRequest(
                "the order must name every member exactly once".into(),
            ));
        }
        Ok(store.reorder_members(crew_id, sessions)?)
    }

    /// Deletes a crew; its sessions stay, outside any crew.
    pub fn delete_crew(&self, id: &str) -> AgentResult<()> {
        if !self.store.lock().unwrap().delete_crew(id)? {
            return Err(AgentError::NotFound("no such crew"));
        }
        Ok(())
    }

    /// Joins, moves within or leaves a crew. Returns the crew this emptied.
    pub fn move_session(
        &self,
        session_id: &str,
        crew_id: Option<&str>,
        before: Option<&str>,
    ) -> AgentResult<Option<Crew>> {
        let mut store = self.store.lock().unwrap();
        if store.get(session_id)?.is_none() {
            return Err(AgentError::NotFound("no such session"));
        }
        if let Some(crew_id) = crew_id {
            if store.crew(crew_id)?.is_none() {
                return Err(AgentError::NotFound("no such crew"));
            }
            if let Some(before) = before
                && (before == session_id || !store.members(crew_id)?.iter().any(|m| m == before))
            {
                return Err(AgentError::BadRequest(
                    "`before` must be another member of that crew".into(),
                ));
            }
        } else if before.is_some() {
            return Err(AgentError::BadRequest(
                "`before` needs a crew to place the session in".into(),
            ));
        }
        Ok(store.move_session(session_id, crew_id, before)?)
    }

    /// Sets or clears a session's role label. The caller has checked that the
    /// note is a role note.
    pub fn set_role(&self, session_id: &str, role: Option<&RoleLabel>) -> AgentResult<()> {
        let store = self.store.lock().unwrap();
        if store.get(session_id)?.is_none() {
            return Err(AgentError::NotFound("no such session"));
        }
        Ok(store.set_role(session_id, role, &now())?)
    }

    /// Fails live and dismisses ended sessions not owned by `account_id`.
    pub fn retire_sessions_not_of(&self, account_id: &str) -> Result<(usize, usize)> {
        let records = self.store.lock().unwrap().list()?;
        let (mut failed, mut dismissed) = (0, 0);
        for mut r in records
            .into_iter()
            .filter(|r| r.owner_user_id != account_id)
        {
            if r.is_ended() {
                self.store.lock().unwrap().delete(&r.id)?;
                self.live.lock().unwrap().sessions.remove(&r.id);
                dismissed += 1;
            } else {
                r.status = "failed".into();
                r.end_reason = Some("owner_removed".into());
                r.ended_at.get_or_insert_with(now);
                self.update_record(&r, events::STORM)?;
                self.forget_stop(&r);
                self.bump(&r.id);
                failed += 1;
            }
        }
        Ok((failed, dismissed))
    }

    /// A removed host (decision 153): its Limits go. Its sessions and what
    /// it last reported about itself stay, as their record.
    pub fn forget_host(&self, host_id: &str) -> Result<()> {
        let store = self.store.lock().unwrap();
        store.forget_host_limits(host_id)?;
        store.forget_host_workspace_prefs(host_id)
    }

    /// A person's top-level start in `workspace` (decision 159).
    pub fn remember_workspace_pref(
        &self,
        host_id: &str,
        workspace: &str,
        write_vault_id: Option<&str>,
    ) -> Result<()> {
        self.store.lock().unwrap().set_workspace_pref(
            host_id,
            workspace,
            write_vault_id,
            &crate::index::now_rfc3339(),
        )
    }

    pub fn workspace_prefs(&self, host_id: &str) -> Result<HashMap<String, store::WorkspacePref>> {
        self.store.lock().unwrap().workspace_prefs(host_id)
    }

    pub fn forget_workspace_pref(&self, host_id: &str, workspace: &str) -> Result<bool> {
        self.store
            .lock()
            .unwrap()
            .forget_workspace_pref(host_id, workspace)
    }

    /// A revoked host: its link is closed and its sessions are failed
    /// (freeze §5.6). The host ends them itself when next refused. Its
    /// Limits stay, for a re-enrollment (decision 153).
    pub fn revoke_host(&self, host_id: &str) -> Result<()> {
        let was_online = self.live.lock().unwrap().hosts.remove(host_id).is_some();
        tracing::info!(host = host_id, was_online, "runtime host revoked");
        self.transition_host_sessions(host_id, events::STORM, |r| {
            (!r.is_ended()).then(|| {
                (
                    "failed".to_string(),
                    Some("host_revoked".into()),
                    None,
                    None,
                )
            })
        })
    }

    // ---- the terminal stream ----------------------------------------------

    /// A receiver that changes whenever the session's output or status does.
    pub fn watch(&self, id: &str) -> watch::Receiver<u64> {
        self.live
            .lock()
            .unwrap()
            .sessions
            .entry(id.to_string())
            .or_insert_with(SessionLive::new)
            .version
            .subscribe()
    }

    pub fn read_output(&self, id: &str, from: u64, max: usize) -> Read {
        let live = self.live.lock().unwrap();
        match live.sessions.get(id) {
            Some(s) => s.cache.read(from, max),
            None if from == 0 => Read::UpToDate,
            None => Read::Ahead,
        }
    }

    /// 145g: the last `lines` lines of a session's terminal, from the
    /// output cache, as its screen and scrollback show them. Empty when
    /// nothing is cached.
    pub fn output_tail(&self, id: &str, lines: usize) -> Vec<String> {
        let bytes = {
            let live = self.live.lock().unwrap();
            let Some(s) = live.sessions.get(id) else {
                return Vec::new();
            };
            let from = s
                .cache
                .floor()
                .max(s.cache.end().saturating_sub(TAIL_BYTES));
            match s.cache.read(from, TAIL_BYTES as usize) {
                Read::Data { bytes, .. } => bytes,
                _ => return Vec::new(),
            }
        };
        let size = match self.store.lock().unwrap().get(id) {
            Ok(Some(r)) => (r.cols, r.rows),
            _ => (80, 24),
        };
        screen_lines(&bytes, size, lines)
    }

    /// Decision 154 (AM110): the screen at the cache's end, for a stream
    /// that asked with `attach=snapshot` at `requested`. `None` means replay
    /// as before: a resume at or above the floor, an empty cache, or one
    /// small enough to replay exactly. The copy is taken under the lock and
    /// rendered off the async runtime.
    pub async fn terminal_snapshot(
        &self,
        id: &str,
        requested: u64,
        size: (u16, u16),
    ) -> Option<TerminalSnapshot> {
        let (bytes, floor, seed) = {
            let live = self.live.lock().unwrap();
            let cache = &live.sessions.get(id)?.cache;
            let floor = cache.floor();
            if !cache.initialized()
                || (requested != 0 && requested >= floor)
                || cache.end() - floor <= snapshot::MIN_RETAINED
            {
                return None;
            }
            (cache.retained(), floor, cache.floor_modes().clone())
        };
        let offset = floor + bytes.len() as u64;
        let rendered =
            tokio::task::spawn_blocking(move || snapshot::render(&bytes, floor, &seed, size))
                .await
                .ok()?;
        Some(TerminalSnapshot {
            offset,
            floor,
            cols: size.0,
            rows: size.1,
            rendered,
        })
    }
}

/// What [`AgentManager::terminal_snapshot`] rendered, at `offset`.
#[derive(Debug)]
pub struct TerminalSnapshot {
    pub offset: u64,
    pub floor: u64,
    pub cols: u16,
    pub rows: u16,
    pub rendered: snapshot::Rendered,
}

/// How much of the end of a session's output a peek reads (145g).
const TAIL_BYTES: u64 = 256 * 1024;
/// The longest line a peek returns, in characters.
const TAIL_LINE_CHARS: usize = 1000;
/// The scrollback a peek renders into, above the screen.
const TAIL_SCROLLBACK: usize = 1000;

/// Terminal output as the person would see it at `(cols, rows)`: run
/// through a terminal emulator, then its scrollback and screen as plain
/// lines, the last `n` non-empty ones kept, each bounded. A TUI that draws
/// by cursor position (Claude Code) reads as its screen, not as every
/// spinner frame it drew.
pub fn screen_lines(bytes: &[u8], (cols, rows): (u16, u16), n: usize) -> Vec<String> {
    let (cols, rows) = (cols.clamp(20, 500), rows.clamp(5, 300));
    let size = |n: u16| std::num::NonZeroU16::new(n).expect("clamped above 0");
    let mut parser = vt100::Parser::new(size(rows), size(cols), TAIL_SCROLLBACK);
    parser.process(bytes);
    parser.screen_mut().set_scrollback(usize::MAX);
    let back = parser.screen().scrollback();
    let rows = usize::from(rows);
    let mut all: Vec<String> = vec![String::new(); back + rows];
    let mut offset = back;
    loop {
        parser.screen_mut().set_scrollback(offset);
        for (r, row) in parser.screen().rows(0, cols).enumerate() {
            all[back - offset + r] = row;
        }
        if offset == 0 {
            break;
        }
        offset = offset.saturating_sub(rows);
    }
    let kept: Vec<String> = all
        .into_iter()
        .map(|l| {
            l.trim_end()
                .chars()
                .take(TAIL_LINE_CHARS)
                .collect::<String>()
        })
        .filter(|l| !l.is_empty())
        .collect();
    kept[kept.len().saturating_sub(n)..].to_vec()
}

/// A session's name: the slug of its context note's title, else
/// `{workspace}-{n}`; a name a live session holds gets `-2`, `-3`, ….
/// Whether `given` names each of `all` exactly once.
fn is_permutation(given: &[String], all: &[String]) -> bool {
    let mut a: Vec<&str> = given.iter().map(String::as_str).collect();
    let mut b: Vec<&str> = all.iter().map(String::as_str).collect();
    a.sort_unstable();
    b.sort_unstable();
    a == b
}

fn origin_workspace(store: &store::Store, session_id: &str) -> Result<String> {
    let mut id = session_id.to_string();
    // Lineage is at most C4's depth; the bound only guards a cycle no
    // trigger allows.
    for _ in 0..=store::spawn::MAX_DEPTH {
        match store.lineage(&id)?.parent_session {
            Some(parent) => id = parent,
            None => break,
        }
    }
    store
        .get(&id)?
        .map(|r| r.workspace)
        .ok_or_else(|| anyhow::anyhow!("no session {id}"))
}

pub fn session_name(title: Option<&str>, workspace: &str, live: &[String]) -> String {
    let taken = |name: &str| live.iter().any(|l| l == name);
    match title.map(slug).filter(|s| !s.is_empty()) {
        Some(base) => {
            if !taken(&base) {
                return base;
            }
            (2..)
                .map(|n| format!("{base}-{n}"))
                .find(|name| !taken(name))
                .expect("an unbounded range")
        }
        None => {
            let base = Some(slug(workspace))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "session".into());
            (1..)
                .map(|n| format!("{base}-{n}"))
                .find(|name| !taken(name))
                .expect("an unbounded range")
        }
    }
}

fn slug(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars().flat_map(char::to_lowercase) {
        if c.is_alphanumeric() {
            out.push(c);
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
        if out.chars().count() >= 48 {
            break;
        }
    }
    out.trim_end_matches('-').to_string()
}

/// Applies a host's report to a record. Unknown statuses are refused rather
/// than stored: the vocabulary is fixed (freeze §7.2).
fn apply_report(r: &mut SessionRecord, report: &StatusReport) -> AgentResult<()> {
    if let Some(title) = report.title.as_deref().and_then(clean_title) {
        r.title = Some(title);
    }
    if let Some(id) = report.harness_session.as_deref()
        && valid_harness_session(&r.provider, id)
    {
        r.harness_session = Some(id.to_string());
    }
    match report.status.as_str() {
        "starting" | "running" => {
            if report.status == "running" {
                r.started_at.get_or_insert_with(now);
            }
            r.status = report.status.clone();
        }
        // 145e: its process stopped at Storm's word; the session goes on.
        "parked" => r.status = "parked".into(),
        "completed" | "failed" | "stopped" => {
            r.status = report.status.clone();
            r.exit_code = report.exit_code;
            r.signal = report.signal;
            r.end_reason = match report.status.as_str() {
                "failed" => Some(
                    report
                        .end_reason
                        .clone()
                        .unwrap_or_else(|| "start_failure".into()),
                ),
                _ => None,
            };
            r.ended_at.get_or_insert_with(now);
        }
        other => {
            return Err(AgentError::BadRequest(format!("unknown status `{other}`")));
        }
    }
    Ok(())
}

/// Whether `id` is a conversation id `provider` could have made. The host
/// checks the same before it ever puts one on a command line
/// (`docs/harness-session-vectors.json` keeps the two in agreement).
pub fn valid_harness_session(provider: &str, id: &str) -> bool {
    match provider {
        // Codex's conversation ids are UUIDs too (v7; decision 130b).
        "claude-code" | "codex" => {
            id.len() == 36
                && id.bytes().enumerate().all(|(i, c)| match i {
                    8 | 13 | 18 | 23 => c == b'-',
                    _ => c.is_ascii_digit() || (b'a'..=b'f').contains(&c),
                })
        }
        "opencode" => id.strip_prefix("ses_").is_some_and(|rest| {
            (1..=64).contains(&rest.len()) && rest.bytes().all(|b| b.is_ascii_alphanumeric())
        }),
        _ => false,
    }
}

/// The host cleans titles (AM43); this only keeps a misbehaving host's text
/// printable and bounded.
fn clean_title(raw: &str) -> Option<String> {
    let text: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .take(TITLE_MAX)
        .collect();
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

const TITLE_MAX: usize = 120;

#[cfg(test)]
mod tests {
    use super::*;

    fn manager() -> (AgentManager, tempdir::TempDir) {
        let dir = tempdir::TempDir::new("storm-agent").unwrap();
        (AgentManager::open(dir.path()).unwrap(), dir)
    }

    fn caps(providers: &[(&str, bool)]) -> Capabilities {
        Capabilities {
            version: "test".into(),
            providers: providers
                .iter()
                .map(|(id, available)| ProviderCap {
                    id: id.to_string(),
                    kind: if *id == "fake" { "fake" } else { "cli" }.into(),
                    interactions: vec!["terminal".into()],
                    available: *available,
                    mcp: None,
                    version: None,
                    source: None,
                    installable: None,
                    install_blocked: None,
                    checksum_verified: None,
                    latest: None,
                    login_command: None,
                    signed_in: None,
                })
                .collect(),
            workspaces: vec!["storm".into(), "site".into()],
            workspace_roots: vec!["/work".into()],
            max_sessions: 2,
            mcp_bridge: true,
            heartbeat: false,
            images: true,
            resume: vec!["claude-code".into(), "opencode".into()],
            provider_credentials: Vec::new(),
            credentials: Vec::new(),
            plugin_mcp_remote: Vec::new(),
            agent_install: false,
            child_workspaces: false,
            workspace_create: false,
            identity: Identity::default(),
            isolation: Isolation::default(),
            workspace_paths: [("storm", "/work/storm"), ("site", "/work/site")]
                .into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .collect(),
            execution: None,
            typed_input: false,
            diag: false,
        }
    }

    fn online(m: &AgentManager, host: &str, c: Capabilities) -> mpsc::UnboundedReceiver<Envelope> {
        let (_, rx) = m.connect_host(host);
        m.hello(
            host,
            Hello {
                capabilities: c,
                sessions: vec![],
                last_cmd_seq: 0,
            },
        )
        .unwrap();
        rx
    }

    fn launch(m: &AgentManager, provider: Option<&str>) -> AgentResult<SessionRecord> {
        launch_with(m, provider, offered()).map(|(r, _)| r)
    }

    fn offered() -> Vec<McpGrant> {
        vec![
            McpGrant {
                id: "storm".into(),
                slug: "storm".into(),
                plugin_origin: None,
            },
            McpGrant {
                id: "mcc_GH".into(),
                slug: "github".into(),
                plugin_origin: None,
            },
        ]
    }

    fn launch_with(
        m: &AgentManager,
        provider: Option<&str>,
        grants: Vec<McpGrant>,
    ) -> AgentResult<(SessionRecord, McpOutcome)> {
        launch_meta(m, provider, grants, LaunchMeta::default()).map(|(r, _, o)| (r, o))
    }

    fn launch_meta(
        m: &AgentManager,
        provider: Option<&str>,
        grants: Vec<McpGrant>,
        meta: LaunchMeta,
    ) -> AgentResult<(SessionRecord, LaunchRecord, McpOutcome)> {
        m.launch(
            "usr_OWNER",
            Launch {
                host_id: "hst_A".into(),
                workspace: "storm".into(),
                provider: provider.map(Into::into),
                interaction: "terminal".into(),
                terminal: TerminalSize { cols: 80, rows: 24 },
                context: None,
                write_vault_id: None,
                allow_vault_writes: false,
                resume_of: None,
                crew: None,
                role: None,
                notify: None,
                spawn: false,
                children_write: false,
                model: None,
                permission_mode: None,
                typed_input: None,
                terminal_brightness: None,
                rerun_of: None,
            },
            meta,
            grants,
        )
        .map(|(r, l, o, _)| (r, l, o))
    }

    fn resume(m: &AgentManager, old: &SessionRecord) -> AgentResult<SessionRecord> {
        m.launch(
            "usr_OWNER",
            Launch {
                host_id: old.host_id.clone(),
                workspace: old.workspace.clone(),
                provider: Some(old.provider.clone()),
                interaction: "terminal".into(),
                terminal: TerminalSize { cols: 80, rows: 24 },
                context: None,
                write_vault_id: None,
                allow_vault_writes: false,
                resume_of: Some(old.id.clone()),
                crew: None,
                role: None,
                notify: None,
                spawn: false,
                children_write: false,
                model: None,
                permission_mode: None,
                typed_input: None,
                terminal_brightness: None,
                rerun_of: None,
            },
            LaunchMeta::default(),
            offered(),
        )
        .map(|(r, _, _, _)| r)
    }

    fn report_harness(m: &AgentManager, id: &str, harness: &str) {
        m.host_status(
            "hst_A",
            id,
            &StatusReport {
                status: "running".into(),
                exit_code: None,
                end_reason: None,
                signal: None,
                title: None,
                activity: None,
                attention: None,
                attention_source: None,
                activity_source: None,
                program_status: None,
                terminal_answered: None,
                terminal_scheme_report: None,
                harness_session: Some(harness.into()),
                mcp_skipped: None,
                mcp_plugin_local: None,
                child_workspace: None,
                terminal_notice: None,
                terminal_notice_dropped: None,
            },
        )
        .unwrap();
    }

    #[test]
    fn conversation_ids_agree_with_the_vectors() {
        let v: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../docs/harness-session-vectors.json"
        ))
        .unwrap();
        for (set, want) in [("valid", true), ("invalid", false)] {
            for case in v[set].as_array().unwrap() {
                let (provider, id) = (
                    case["provider"].as_str().unwrap(),
                    case["id"].as_str().unwrap(),
                );
                assert_eq!(
                    valid_harness_session(provider, id),
                    want,
                    "{provider} {id:?}"
                );
            }
        }
    }

    /// Decision 89: the host's id for the conversation is kept, and a resume
    /// reopens it on the same host, workspace and agent, once at a time.
    #[test]
    fn a_resume_reopens_the_reported_conversation() {
        let (m, _dir) = manager();
        let mut rx = online(&m, "hst_A", caps(&[("claude-code", true), ("shell", true)]));
        let first = launch(&m, Some("claude-code")).unwrap();
        let _start = rx.try_recv().unwrap();
        let uuid = "80d0cf8c-8176-43b4-8206-7908d74d1387";
        report_harness(&m, &first.id, "ses_notclaude");
        assert_eq!(m.get(&first.id).unwrap().harness_session, None);
        report_harness(&m, &first.id, uuid);
        assert_eq!(
            m.get(&first.id).unwrap().harness_session.as_deref(),
            Some(uuid)
        );
        assert!(matches!(resume(&m, &first), Err(AgentError::Conflict(_))));

        end(&m, &first.id);
        let mut moved = m.get(&first.id).unwrap();
        moved.workspace = "site".into();
        assert!(matches!(resume(&m, &moved), Err(AgentError::BadRequest(_))));

        let second = resume(&m, &m.get(&first.id).unwrap()).unwrap();
        assert_eq!(second.harness_session.as_deref(), Some(uuid));
        assert_eq!(second.resumed_from.as_deref(), Some(first.id.as_str()));
        assert_eq!(second.provider, "claude-code");
        let wire = serde_json::to_value(rx.try_recv().unwrap()).unwrap();
        assert_eq!(wire["type"], "start");
        assert_eq!(wire["resume"], uuid);
        // 136e: the host is told whose conversation it is.
        assert_eq!(wire["resumed_from"], first.id.as_str());
        assert_eq!(
            m.get(&second.id).unwrap().resumed_from.as_deref(),
            Some(first.id.as_str())
        );

        // One terminal per conversation.
        assert!(matches!(
            resume(&m, &m.get(&first.id).unwrap()),
            Err(AgentError::Conflict(_))
        ));
        end(&m, &second.id);
        assert!(resume(&m, &m.get(&first.id).unwrap()).is_ok());
    }

    #[test]
    fn a_resume_is_refused_without_a_conversation_or_a_host_that_can() {
        let (m, _dir) = manager();
        let _rx = online(&m, "hst_A", caps(&[("claude-code", true), ("shell", true)]));
        let shell = launch(&m, Some("shell")).unwrap();
        end(&m, &shell.id);
        assert!(matches!(
            resume(&m, &m.get(&shell.id).unwrap()),
            Err(AgentError::Conflict(_))
        ));

        let claude = launch(&m, Some("claude-code")).unwrap();
        report_harness(&m, &claude.id, "80d0cf8c-8176-43b4-8206-7908d74d1387");
        end(&m, &claude.id);
        let mut old = caps(&[("claude-code", true)]);
        old.resume.clear();
        let _rx = online(&m, "hst_A", old);
        assert!(matches!(
            resume(&m, &m.get(&claude.id).unwrap()),
            Err(AgentError::Conflict(_))
        ));
        // Never a fallback to another agent.
        let _rx = online(
            &m,
            "hst_A",
            caps(&[("claude-code", false), ("shell", true)]),
        );
        assert!(matches!(
            resume(&m, &m.get(&claude.id).unwrap()),
            Err(AgentError::Conflict(_))
        ));
    }

    fn with_context(title: &str, write_vault: Option<&str>) -> LaunchMeta {
        LaunchMeta {
            context: Some(store::Context {
                vault_id: "vlt_PERSONAL".into(),
                note_id: "0b5e1d2c-note".into(),
                title: title.into(),
            }),
            write_vault_id: write_vault.map(Into::into),
            ..LaunchMeta::default()
        }
    }

    fn end(m: &AgentManager, id: &str) {
        m.host_status(
            "hst_A",
            id,
            &StatusReport {
                status: "completed".into(),
                exit_code: Some(0),
                end_reason: None,
                signal: None,
                title: None,
                activity: None,
                attention: None,
                attention_source: None,
                activity_source: None,
                program_status: None,
                terminal_answered: None,
                terminal_scheme_report: None,
                harness_session: None,
                mcp_skipped: None,
                mcp_plugin_local: None,
                child_workspace: None,
                terminal_notice: None,
                terminal_notice_dropped: None,
            },
        )
        .unwrap();
    }

    #[test]
    fn the_launch_record_round_trips_through_a_restart() {
        let dir = tempdir::TempDir::new("storm-agent-launch").unwrap();
        let (id, launched) = {
            let m = AgentManager::open(dir.path()).unwrap();
            let _rx = online(&m, "hst_A", caps(&[("claude-code", true)]));
            let (r, launch, _) = launch_meta(
                &m,
                None,
                offered(),
                with_context("Gateway spec", Some("vlt_WORK")),
            )
            .unwrap();
            (r.id, launch)
        };
        let m = AgentManager::open(dir.path()).unwrap();
        let back = m.launch_of(&id).unwrap().unwrap();
        assert_eq!(back, launched);
        assert_eq!(back.name, "gateway-spec");
        assert_eq!(back.write_vault_id.as_deref(), Some("vlt_WORK"));
        let c = back.context.unwrap();
        assert_eq!(
            (c.vault_id.as_str(), c.note_id.as_str(), c.title.as_str()),
            ("vlt_PERSONAL", "0b5e1d2c-note", "Gateway spec")
        );
        assert_eq!(m.launch_of("ags_NOPE").unwrap(), None);
    }

    #[test]
    fn a_session_without_storm_has_no_write_vault_and_no_opening_prompt() {
        let (m, _d) = manager();
        let mut rx = online(&m, "hst_A", caps(&[("shell", true)]));
        let (_, launch, outcome) = launch_meta(
            &m,
            Some("shell"),
            offered(),
            with_context("Gateway spec", Some("vlt_WORK")),
        )
        .unwrap();
        assert_eq!(outcome, McpOutcome::Shell);
        assert_eq!(launch.write_vault_id, None);
        assert!(
            launch.context.is_some(),
            "the context is still the session's"
        );
        let wire = serde_json::to_value(rx.try_recv().unwrap()).unwrap();
        assert!(wire.get("context").is_none(), "{wire}");
    }

    #[test]
    fn a_launch_role_sets_the_start_flag_only_for_a_session_that_reads_storm() {
        let (m, _d) = manager();
        let mut c = caps(&[("claude-code", true), ("shell", true)]);
        c.max_sessions = 8;
        let mut rx = online(&m, "hst_A", c);
        let role = store::Context {
            vault_id: "vlt_KIT".into(),
            note_id: "note-reviewer".into(),
            title: "Storm Reviewer".into(),
        };
        let label = RoleLabel {
            vault_id: "vlt_KIT".into(),
            note_id: "note-reviewer".into(),
        };
        let with_role = || LaunchMeta {
            role: Some(role.clone()),
            label: Some(label.clone()),
            ..LaunchMeta::default()
        };
        let start = |rx: &mut mpsc::UnboundedReceiver<Envelope>| {
            serde_json::to_value(rx.try_recv().unwrap()).unwrap()
        };

        // Reads Storm: the role is the launch's, and the host is told.
        let (r, launch, _) = launch_meta(&m, None, offered(), with_role()).unwrap();
        assert_eq!(launch.role, Some(role.clone()));
        assert_eq!(start(&mut rx)["context"], true);
        assert_eq!(m.role_of(&r.id).unwrap(), Some(label.clone()));
        assert_eq!(
            m.launch_of(&r.id).unwrap().unwrap().role,
            Some(role.clone())
        );

        // Neither a note nor a role: no flag.
        launch_meta(&m, None, offered(), LaunchMeta::default()).unwrap();
        assert!(start(&mut rx).get("context").is_none());

        // Without Storm's connection the role is a label only (138g).
        for (provider, grants) in [(Some("shell"), offered()), (None, offered()[1..].to_vec())] {
            let (r, launch, _) = launch_meta(&m, provider, grants, with_role()).unwrap();
            assert_eq!(launch.role, None, "{provider:?}");
            let wire = start(&mut rx);
            assert!(wire.get("context").is_none(), "{wire}");
            assert_eq!(m.role_of(&r.id).unwrap(), Some(label.clone()));
        }
    }

    #[test]
    fn a_launch_joins_or_starts_its_crew_before_start_and_refuses_an_unknown_one() {
        let (m, _d) = manager();
        let mut c = caps(&[("claude-code", true)]);
        c.max_sessions = 8;
        let mut rx = online(&m, "hst_A", c);
        let crew = |join: CrewJoin| LaunchMeta {
            crew: Some(join),
            ..LaunchMeta::default()
        };
        let (a, _, _) = launch_meta(
            &m,
            None,
            offered(),
            crew(CrewJoin::New {
                name: "Release".into(),
                color: "sage".into(),
            }),
        )
        .unwrap();
        let made = m.membership(&a.id).unwrap().unwrap();
        assert_eq!(m.crews().unwrap()[0].name, "Release");
        let (b, _, _) = launch_meta(
            &m,
            None,
            offered(),
            crew(CrewJoin::Existing(made.id.clone())),
        )
        .unwrap();
        // A resume's join lands right after its predecessor.
        let (c, _, _) =
            launch_meta(&m, None, offered(), crew(CrewJoin::After(a.id.clone()))).unwrap();
        assert_eq!(
            m.store.lock().unwrap().members(&made.id).unwrap(),
            [a.id.clone(), c.id.clone(), b.id.clone()]
        );
        while rx.try_recv().is_ok() {}

        let before = m.list().unwrap().len();
        let refused = launch_meta(
            &m,
            None,
            offered(),
            crew(CrewJoin::Existing("crw_NOPE".into())),
        );
        assert!(
            matches!(refused, Err(AgentError::NotFound(_))),
            "{refused:?}"
        );
        assert_eq!(m.list().unwrap().len(), before, "no session is left behind");
        assert!(rx.try_recv().is_err(), "nothing was sent to the host");
    }

    #[test]
    fn no_note_data_reaches_the_start_command_only_the_context_flag() {
        let (m, _d) = manager();
        let mut rx = online(&m, "hst_A", caps(&[("claude-code", true)]));
        let marker = "MARKER-7f3a";
        let meta = LaunchMeta {
            context: Some(store::Context {
                vault_id: format!("vlt_{marker}"),
                note_id: format!("note-{marker}"),
                title: format!("Plan {marker}"),
            }),
            write_vault_id: Some(format!("vlt_{marker}")),
            ..LaunchMeta::default()
        };
        launch_meta(&m, None, offered(), meta).unwrap();
        let wire = serde_json::to_string(&rx.try_recv().unwrap()).unwrap();
        assert!(!wire.contains(marker), "note data reached the host: {wire}");
        assert!(!wire.to_lowercase().contains("marker"), "{wire}");
        let wire: serde_json::Value = serde_json::from_str(&wire).unwrap();
        assert_eq!(wire["context"], true);
        let keys: Vec<&str> = wire
            .as_object()
            .unwrap()
            .keys()
            .map(|k| k.as_str())
            .collect();
        assert_eq!(
            keys,
            [
                "cmd_seq",
                "context",
                "interaction",
                "mcp",
                "provider",
                "session",
                "terminal",
                "type",
                "workspace"
            ],
            "the start command grew a field"
        );

        let (_, _) = launch_with(&m, None, offered()).unwrap();
        let wire = serde_json::to_value(rx.try_recv().unwrap()).unwrap();
        assert!(wire.get("context").is_none(), "{wire}");
    }

    #[test]
    fn a_name_is_the_notes_slug_or_the_workspaces_and_a_live_duplicate_is_numbered() {
        assert_eq!(
            session_name(Some("Gateway spec"), "storm", &[]),
            "gateway-spec"
        );
        assert_eq!(
            session_name(Some("  Q3: Plan / Review!! "), "storm", &[]),
            "q3-plan-review"
        );
        assert_eq!(session_name(Some("Café notes"), "storm", &[]), "café-notes");
        assert_eq!(session_name(Some("???"), "storm", &[]), "storm-1");
        assert_eq!(session_name(None, "storm", &[]), "storm-1");
        assert_eq!(session_name(None, "My Site", &[]), "my-site-1");
        let live = vec!["gateway-spec".to_string(), "gateway-spec-2".to_string()];
        assert_eq!(
            session_name(Some("Gateway spec"), "storm", &live),
            "gateway-spec-3"
        );
        let live = vec!["storm-1".to_string(), "storm-3".to_string()];
        assert_eq!(session_name(None, "storm", &live), "storm-2");
        assert!(
            session_name(Some(&"word ".repeat(40)), "storm", &[])
                .chars()
                .count()
                <= 48
        );
    }

    #[test]
    fn only_a_live_session_holds_its_name() {
        let (m, _d) = manager();
        let _rx = online(&m, "hst_A", caps(&[("claude-code", true)]));
        let meta = || with_context("Gateway spec", None);
        let (a, la, _) = launch_meta(&m, None, offered(), meta()).unwrap();
        let (b, lb, _) = launch_meta(&m, None, offered(), meta()).unwrap();
        assert_eq!(
            (la.name.as_str(), lb.name.as_str()),
            ("gateway-spec", "gateway-spec-2")
        );
        end(&m, &a.id);
        let (_, lc, _) = launch_meta(&m, None, offered(), meta()).unwrap();
        assert_eq!(lc.name, "gateway-spec", "an ended session frees its name");
        end(&m, &b.id);
        let (_, ld, _) = launch_meta(&m, None, offered(), LaunchMeta::default()).unwrap();
        assert_eq!(ld.name, "storm-1");
    }

    #[test]
    fn writes_keep_created_follow_the_latest_version_and_survive_a_dismissal() {
        let (m, _d) = manager();
        let _rx = online(&m, "hst_A", caps(&[("claude-code", true)]));
        let a = launch(&m, None).unwrap();
        let b = launch(&m, None).unwrap();
        let w = |session: &str, note: &str, kind: &str, version: i64, at: &str| WriteRecord {
            session_id: session.into(),
            vault_id: "vlt_W".into(),
            note_id: Some(note.into()),
            path: None,
            kind: kind.into(),
            version: Some(version),
            at: at.into(),
        };
        let script = |session: &str, path: &str, kind: &str, at: &str| WriteRecord {
            session_id: session.into(),
            vault_id: "vlt_W".into(),
            note_id: None,
            path: Some(path.into()),
            kind: kind.into(),
            version: None,
            at: at.into(),
        };
        m.record_write(&w(&a.id, "n1", "created", 1, "2026-10-08T10:00:00.000Z"))
            .unwrap();
        m.record_write(&w(&a.id, "n1", "edited", 2, "2026-10-08T10:01:00.000Z"))
            .unwrap();
        m.record_write(&w(&a.id, "n2", "edited", 7, "2026-10-08T10:02:00.000Z"))
            .unwrap();
        let mine = m.writes_of(&a.id).unwrap();
        assert_eq!(
            mine.iter()
                .map(|w| (w.note_id.as_deref(), w.kind.as_str(), w.version))
                .collect::<Vec<_>>(),
            [
                (Some("n2"), "edited", Some(7)),
                (Some("n1"), "created", Some(2))
            ],
            "newest first, one row per note, created stays created"
        );
        assert_eq!(m.write_count(&a.id).unwrap(), 2);

        // A kit script is one row per path, beside the notes.
        m.record_write(&script(
            &a.id,
            "scripts/x.sh",
            "script_created",
            "2026-10-08T10:02:10.000Z",
        ))
        .unwrap();
        m.record_write(&script(
            &a.id,
            "scripts/x.sh",
            "script_edited",
            "2026-10-08T10:02:20.000Z",
        ))
        .unwrap();
        m.record_write(&script(
            &a.id,
            "scripts/y.sh",
            "script_edited",
            "2026-10-08T10:02:30.000Z",
        ))
        .unwrap();
        let mine = m.writes_of(&a.id).unwrap();
        assert_eq!(
            mine.iter()
                .take(2)
                .map(|w| (
                    w.path.as_deref(),
                    w.kind.as_str(),
                    w.note_id.as_deref(),
                    w.version
                ))
                .collect::<Vec<_>>(),
            [
                (Some("scripts/y.sh"), "script_edited", None, None),
                (Some("scripts/x.sh"), "script_created", None, None)
            ]
        );
        assert_eq!(m.write_count(&a.id).unwrap(), 4);

        // Session b edits n1 later: it is the latest writer; a still lists it.
        m.record_write(&w(&b.id, "n1", "edited", 3, "2026-10-08T10:03:00.000Z"))
            .unwrap();
        assert_eq!(
            m.latest_write("vlt_W", "n1").unwrap().unwrap().session_id,
            b.id
        );
        assert_eq!(
            m.latest_write("vlt_W", "n2").unwrap().unwrap().session_id,
            a.id
        );
        assert_eq!(m.latest_write("vlt_W", "n3").unwrap(), None);
        let latest = m.latest_writes("vlt_W").unwrap();
        assert_eq!(
            latest
                .iter()
                .map(|w| (w.note_id.as_deref(), w.session_id.as_str(), w.version))
                .collect::<Vec<_>>(),
            [
                (Some("n1"), b.id.as_str(), Some(3)),
                (Some("n2"), a.id.as_str(), Some(7))
            ],
            "scripts are not notes, so not provenance"
        );
        assert!(m.latest_writes("vlt_OTHER").unwrap().is_empty());
        assert_eq!(m.write_count(&a.id).unwrap(), 4);

        end(&m, &b.id);
        m.dismiss(&b.id).unwrap();
        assert_eq!(
            m.latest_write("vlt_W", "n1").unwrap().unwrap().session_id,
            b.id
        );
        assert!(
            m.launch_of(&b.id).unwrap().is_some(),
            "the name still resolves"
        );
    }

    #[test]
    fn a_launch_grants_the_offered_connections_and_tells_the_host_ids_and_slugs_only() {
        let (m, _d) = manager();
        let mut rx = online(&m, "hst_A", caps(&[("claude-code", true)]));
        let (r, outcome) = launch_with(&m, None, offered()).unwrap();
        assert_eq!(outcome, McpOutcome::Granted(offered()));
        let cmd = rx.try_recv().unwrap();
        let wire = serde_json::to_value(&cmd).unwrap();
        assert_eq!(
            wire["mcp"],
            serde_json::json!([{"id": "storm", "slug": "storm"}, {"id": "mcc_GH", "slug": "github"}])
        );
        // Persisted before `start`, and revocable.
        assert_eq!(
            m.grant(&r.id, "mcc_GH").unwrap(),
            Some(("github".into(), false))
        );
        assert_eq!(m.grant(&r.id, "mcc_OTHER").unwrap(), None);
        assert_eq!(m.revoke_grants_for("mcc_GH").unwrap(), 1);
        assert_eq!(m.grant(&r.id, "mcc_GH").unwrap(), None);
        assert_eq!(m.grants_of(&r.id).unwrap().len(), 1);
    }

    #[test]
    fn a_sessions_integrations_are_launch_history_named_as_at_launch() {
        let (m, _d) = manager();
        let _rx = online(&m, "hst_A", caps(&[("claude-code", true), ("shell", true)]));
        let meta = LaunchMeta {
            integration_names: [("mcc_GH".to_string(), "GitHub".to_string())].into(),
            ..LaunchMeta::default()
        };
        let (r, _, _) = launch_meta(&m, None, offered(), meta).unwrap();
        let want = vec![store::SessionIntegration {
            id: "mcc_GH".into(),
            slug: "github".into(),
            display_name: "GitHub".into(),
        }];
        assert_eq!(m.integrations_of(&r.id).unwrap(), want, "storm is not one");
        // A disconnect revokes the grant, not the history.
        m.revoke_grants_for("mcc_GH").unwrap();
        assert_eq!(m.integrations_of(&r.id).unwrap(), want);

        let (shell, _) = launch_with(&m, Some("shell"), offered()).unwrap();
        assert!(m.integrations_of(&shell.id).unwrap().is_empty());
        end(&m, &r.id);
        end(&m, &shell.id);

        // A session launched before names were kept shows its grants' slugs.
        let (old, _) = launch_with(&m, None, offered()).unwrap();
        m.store
            .lock()
            .unwrap()
            .conn
            .execute(
                "DELETE FROM session_integrations WHERE session_id = ?1",
                rusqlite::params![old.id],
            )
            .unwrap();
        assert_eq!(
            m.integrations_of(&old.id).unwrap()[0].display_name,
            "github"
        );
    }

    #[test]
    fn shell_and_old_hosts_get_no_grants_and_start_carries_none() {
        // G-D9 and spec §6: `shell` gets nothing; a host without
        // `mcp_bridge` gets nothing and the launch says so.
        let (m, _d) = manager();
        let mut rx = online(&m, "hst_A", caps(&[("shell", true)]));
        let (r, outcome) = launch_with(&m, Some("shell"), offered()).unwrap();
        assert_eq!(outcome, McpOutcome::Shell);
        assert!(m.grants_of(&r.id).unwrap().is_empty());
        let wire = serde_json::to_value(rx.try_recv().unwrap()).unwrap();
        assert!(wire.get("mcp").is_none(), "{wire}");

        let (m, _d) = manager();
        let mut old = caps(&[("claude-code", true)]);
        old.mcp_bridge = false;
        let mut rx = online(&m, "hst_A", old);
        let (r, outcome) = launch_with(&m, None, offered()).unwrap();
        assert_eq!(outcome, McpOutcome::OldHost);
        assert!(m.grants_of(&r.id).unwrap().is_empty());
        let wire = serde_json::to_value(rx.try_recv().unwrap()).unwrap();
        assert!(wire.get("mcp").is_none(), "{wire}");
        // Token sync (decision 124): nothing deliverable, nothing named.
        assert!(wire.get("provider_credential").is_none(), "{wire}");
        assert_eq!(m.requested_credential(&r.id), None);
    }

    #[test]
    fn a_provider_the_host_cannot_confine_gets_no_grants() {
        // Decision 130a: a host that says a provider cannot have Storm's MCP
        // (Cursor, Command Code) is believed: no grants, no write vault, and
        // nothing in `start`. One that does not say keeps the old rule.
        let (m, _d) = manager();
        let mut c = caps(&[("cursor", true), ("my-agent", true)]);
        c.providers[0].mcp = Some(false);
        let mut rx = online(&m, "hst_A", c);
        let meta = LaunchMeta {
            write_vault_id: Some("vlt_A".into()),
            ..LaunchMeta::default()
        };
        let (r, launch, outcome) = launch_meta(&m, Some("cursor"), offered(), meta).unwrap();
        assert_eq!(outcome, McpOutcome::Unsupported);
        assert!(m.grants_of(&r.id).unwrap().is_empty());
        assert_eq!(launch.write_vault_id, None);
        let wire = serde_json::to_value(rx.try_recv().unwrap()).unwrap();
        assert!(wire.get("mcp").is_none(), "{wire}");

        let (r, outcome) = launch_with(&m, Some("my-agent"), offered()).unwrap();
        assert!(matches!(outcome, McpOutcome::Granted(_)), "{outcome:?}");
        assert!(!m.grants_of(&r.id).unwrap().is_empty());
    }

    fn launch_synced(
        m: &AgentManager,
        provider: Option<&str>,
        deliverable: Option<&'static str>,
    ) -> (SessionRecord, CredentialOutcome) {
        let meta = LaunchMeta {
            provider_credential: deliverable,
            ..LaunchMeta::default()
        };
        let (r, _, _, c) = m
            .launch(
                "usr_OWNER",
                Launch {
                    host_id: "hst_A".into(),
                    workspace: "storm".into(),
                    provider: provider.map(Into::into),
                    interaction: "terminal".into(),
                    terminal: TerminalSize { cols: 80, rows: 24 },
                    context: None,
                    write_vault_id: None,
                    allow_vault_writes: false,
                    resume_of: None,
                    crew: None,
                    role: None,
                    notify: None,
                    spawn: false,
                    children_write: false,
                    model: None,
                    permission_mode: None,
                    typed_input: None,
                    terminal_brightness: None,
                    rerun_of: None,
                },
                meta,
                offered(),
            )
            .unwrap();
        (r, c)
    }

    #[test]
    fn start_names_the_credential_only_for_claude_code_on_a_capable_host() {
        const KIND: &str = "claude_subscription_token";
        let (m, _d) = manager();
        let mut c = caps(&[("claude-code", true), ("opencode", true), ("shell", true)]);
        c.max_sessions = 0;
        c.provider_credentials = vec![KIND.into()];
        let mut rx = online(&m, "hst_A", c);
        let (r, outcome) = launch_synced(&m, None, Some(KIND));
        assert_eq!(outcome, CredentialOutcome::Synced(KIND));
        let wire = serde_json::to_value(rx.try_recv().unwrap()).unwrap();
        assert_eq!(wire["provider_credential"], KIND, "{wire}");
        assert_eq!(m.requested_credential(&r.id), Some(KIND));
        // Not deliverable to this host: the bytes are the native ones.
        let (r, outcome) = launch_synced(&m, None, None);
        assert_eq!(outcome, CredentialOutcome::Native);
        let wire = serde_json::to_value(rx.try_recv().unwrap()).unwrap();
        assert!(wire.get("provider_credential").is_none(), "{wire}");
        assert_eq!(m.requested_credential(&r.id), None);
        // AC-TS17: other providers never.
        for provider in ["opencode", "shell"] {
            let (r, outcome) = launch_synced(&m, Some(provider), Some(KIND));
            assert_eq!(outcome, CredentialOutcome::Native, "{provider}");
            let wire = serde_json::to_value(rx.try_recv().unwrap()).unwrap();
            assert!(wire.get("provider_credential").is_none(), "{wire}");
            assert_eq!(m.requested_credential(&r.id), None);
        }

        // A host that does not advertise the kind is an old host.
        let (m, _d) = manager();
        let mut rx = online(&m, "hst_A", caps(&[("claude-code", true)]));
        let (r, outcome) = launch_synced(&m, None, Some(KIND));
        assert_eq!(outcome, CredentialOutcome::OldHost);
        assert_eq!(r.status, "starting");
        let wire = serde_json::to_value(rx.try_recv().unwrap()).unwrap();
        assert!(wire.get("provider_credential").is_none(), "{wire}");
    }

    #[test]
    fn an_old_host_hello_has_no_provider_credentials() {
        let hello: Hello = serde_json::from_value(serde_json::json!({
            "version": "0.7.0", "providers": [], "workspaces": [], "max_sessions": 1,
        }))
        .unwrap();
        assert!(hello.capabilities.provider_credentials.is_empty());
        let hello: Hello = serde_json::from_value(serde_json::json!({
            "providers": [], "provider_credentials": ["claude_subscription_token"],
        }))
        .unwrap();
        assert_eq!(
            hello.capabilities.provider_credentials,
            ["claude_subscription_token"]
        );
    }

    #[test]
    fn an_unsolicited_message_goes_down_the_link_only_for_a_live_session() {
        let (m, _d) = manager();
        let mut rx = online(&m, "hst_A", caps(&[("claude-code", true)]));
        let r = launch(&m, None).unwrap();
        let _start = rx.try_recv().unwrap();
        let msg =
            serde_json::json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"});
        m.mcp_message(&r.id, "mcc_GH", msg.clone());
        let wire = serde_json::to_value(rx.try_recv().unwrap()).unwrap();
        assert_eq!(wire["type"], "mcp.message");
        assert_eq!(wire["session"], r.id);
        assert_eq!(wire["connection"], "mcc_GH");
        assert_eq!(wire["message"], msg);
        m.mcp_message("ags_NOPE", "mcc_GH", msg);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn a_launch_sends_start_and_the_host_drives_the_status() {
        let (m, _d) = manager();
        let mut rx = online(&m, "hst_A", caps(&[("claude-code", true)]));
        let r = launch(&m, None).unwrap();
        assert_eq!(r.status, "starting");
        assert_eq!(r.provider, "claude-code");
        let cmd = rx.try_recv().unwrap();
        assert_eq!(cmd.cmd_seq, 1);
        assert!(
            matches!(cmd.command, Command::Start { ref provider, .. } if provider == "claude-code")
        );

        m.host_status(
            "hst_A",
            &r.id,
            &StatusReport {
                status: "running".into(),
                exit_code: None,
                end_reason: None,
                signal: None,
                title: None,
                activity: None,
                attention: None,
                attention_source: None,
                activity_source: None,
                program_status: None,
                terminal_answered: None,
                terminal_scheme_report: None,
                harness_session: None,
                mcp_skipped: None,
                mcp_plugin_local: None,
                child_workspace: None,
                terminal_notice: None,
                terminal_notice_dropped: None,
            },
        )
        .unwrap();
        assert_eq!(m.get(&r.id).unwrap().status, "running");
        m.host_status(
            "hst_A",
            &r.id,
            &StatusReport {
                status: "completed".into(),
                exit_code: Some(0),
                end_reason: None,
                signal: None,
                title: None,
                activity: None,
                attention: None,
                attention_source: None,
                activity_source: None,
                program_status: None,
                terminal_answered: None,
                terminal_scheme_report: None,
                harness_session: None,
                mcp_skipped: None,
                mcp_plugin_local: None,
                child_workspace: None,
                terminal_notice: None,
                terminal_notice_dropped: None,
            },
        )
        .unwrap();
        let done = m.get(&r.id).unwrap();
        assert_eq!(
            (done.status.as_str(), done.exit_code),
            ("completed", Some(0))
        );
        // An ending is final.
        m.host_status(
            "hst_A",
            &r.id,
            &StatusReport {
                status: "running".into(),
                exit_code: None,
                end_reason: None,
                signal: None,
                title: None,
                activity: None,
                attention: None,
                attention_source: None,
                activity_source: None,
                program_status: None,
                terminal_answered: None,
                terminal_scheme_report: None,
                harness_session: None,
                mcp_skipped: None,
                mcp_plugin_local: None,
                child_workspace: None,
                terminal_notice: None,
                terminal_notice_dropped: None,
            },
        )
        .unwrap();
        assert_eq!(m.get(&r.id).unwrap().status, "completed");
    }

    #[test]
    fn a_missing_provider_falls_back_and_says_so() {
        let (m, _d) = manager();
        let _rx = online(
            &m,
            "hst_A",
            caps(&[("claude-code", false), ("opencode", true), ("shell", true)]),
        );
        let r = launch(&m, None).unwrap();
        assert_eq!(r.provider, "opencode");
        assert_eq!(
            r.provider_fallback,
            Some(Fallback {
                requested: "claude-code".into(),
                used: "opencode".into(),
                reason: "not_installed".into()
            })
        );
        // No supported provider at all is a 422, not a silent pick.
        let (m, _d) = manager();
        let _rx = online(&m, "hst_A", caps(&[("claude-code", false)]));
        assert!(matches!(launch(&m, None), Err(AgentError::NoProvider)));
    }

    #[test]
    fn launches_respect_the_hosts_limits() {
        let (m, _d) = manager();
        let _rx = online(&m, "hst_A", caps(&[("shell", true)]));
        launch(&m, Some("shell")).unwrap();
        launch(&m, Some("shell")).unwrap();
        assert!(matches!(
            launch(&m, Some("shell")),
            Err(AgentError::TooManySessions)
        ));
        let bad = m.launch(
            "u",
            Launch {
                host_id: "hst_A".into(),
                workspace: "../etc".into(),
                provider: None,
                interaction: "terminal".into(),
                terminal: TerminalSize { cols: 80, rows: 24 },
                context: None,
                write_vault_id: None,
                allow_vault_writes: false,
                resume_of: None,
                crew: None,
                role: None,
                notify: None,
                spawn: false,
                children_write: false,
                model: None,
                permission_mode: None,
                typed_input: None,
                terminal_brightness: None,
                rerun_of: None,
            },
            LaunchMeta::default(),
            Vec::new(),
        );
        assert!(matches!(bad, Err(AgentError::BadRequest(_))));
    }

    #[test]
    fn an_offline_host_refuses_input_and_launches() {
        let (m, _d) = manager();
        let (generation, _rx) = m.connect_host("hst_A");
        m.hello(
            "hst_A",
            Hello {
                capabilities: caps(&[("shell", true)]),
                sessions: vec![],
                last_cmd_seq: 0,
            },
        )
        .unwrap();
        let r = launch(&m, Some("shell")).unwrap();
        m.host_status(
            "hst_A",
            &r.id,
            &StatusReport {
                status: "running".into(),
                exit_code: None,
                end_reason: None,
                signal: None,
                title: None,
                activity: None,
                attention: None,
                attention_source: None,
                activity_source: None,
                program_status: None,
                terminal_answered: None,
                terminal_scheme_report: None,
                harness_session: None,
                mcp_skipped: None,
                mcp_plugin_local: None,
                child_workspace: None,
                terminal_notice: None,
                terminal_notice_dropped: None,
            },
        )
        .unwrap();

        m.disconnect_host("hst_A", generation);
        assert_eq!(m.get(&r.id).unwrap().status, "unknown");
        assert!(matches!(m.input(&r.id, b"x"), Err(AgentError::HostOffline)));
        assert!(matches!(
            launch(&m, Some("shell")),
            Err(AgentError::HostOffline)
        ));
    }

    fn sent_starts(rx: &mut mpsc::UnboundedReceiver<Envelope>) -> Vec<String> {
        let mut starts = Vec::new();
        while let Ok(e) = rx.try_recv() {
            if let Command::Start { session, .. } = e.command {
                starts.push(session);
            }
        }
        starts
    }

    fn sent_ends(rx: &mut mpsc::UnboundedReceiver<Envelope>) -> Vec<String> {
        let mut ends = Vec::new();
        while let Ok(e) = rx.try_recv() {
            if let Command::End { session } = e.command {
                ends.push(session);
            }
        }
        ends
    }

    fn hello_with(m: &AgentManager, sessions: Vec<ReportedSession>) {
        m.hello(
            "hst_A",
            Hello {
                capabilities: caps(&[("shell", true)]),
                sessions,
                last_cmd_seq: 0,
            },
        )
        .unwrap();
    }

    /// Round 4's stray launch: a launch refused because its host is offline
    /// leaves nothing behind. No session is written, and when the host
    /// comes back nothing is started on it.
    #[test]
    fn a_launch_refused_offline_is_never_kept_or_replayed() {
        let (m, _d) = manager();
        let mut rx = online(&m, "hst_A", caps(&[("shell", true)]));
        let (generation, _) = {
            let live = m.live.lock().unwrap();
            (live.hosts["hst_A"].generation, ())
        };
        m.disconnect_host("hst_A", generation);
        drop(rx);
        assert!(matches!(
            launch(&m, Some("shell")),
            Err(AgentError::HostOffline)
        ));
        assert!(m.list().unwrap().is_empty(), "nothing written");
        assert!(m.live.lock().unwrap().starts.is_empty());

        let (_, rx2) = m.connect_host("hst_A");
        rx = rx2;
        hello_with(&m, vec![]);
        assert!(sent_starts(&mut rx).is_empty(), "nothing replayed");
        assert!(m.list().unwrap().is_empty());
    }

    /// A start whose link went down before its host reported it has failed:
    /// it is never left `unknown` to come back as running. When the host
    /// asks to go on with it, it is told `start_unwanted`; a host that ran
    /// it anyway is told to end it, and the session stays failed. A start
    /// the host reported is `unknown` across a drop, as before.
    #[test]
    fn a_start_its_link_lost_before_the_host_took_it_never_runs_later() {
        let (m, _d) = manager();
        let mut rx = online(&m, "hst_A", caps(&[("shell", true)]));
        let generation = m.live.lock().unwrap().hosts["hst_A"].generation;
        let late = launch(&m, Some("shell")).unwrap();
        let taken = launch(&m, Some("shell")).unwrap();
        assert_eq!(sent_starts(&mut rx), [late.id.clone(), taken.id.clone()]);
        m.host_status("hst_A", &taken.id, &report("running", None, None))
            .unwrap();

        m.disconnect_host("hst_A", generation);
        let r = m.get(&late.id).unwrap();
        assert_eq!(
            (r.status.as_str(), r.end_reason.as_deref()),
            ("failed", Some("start_failure"))
        );
        assert_eq!(m.get(&taken.id).unwrap().status, "unknown");

        let (_, mut rx) = m.connect_host("hst_A");
        assert!(matches!(
            m.host_status("hst_A", &late.id, &report("starting", None, None)),
            Err(AgentError::Conflict(code)) if code == START_UNWANTED
        ));
        assert!(sent_ends(&mut rx).is_empty());
        m.host_status("hst_A", &late.id, &report("running", None, None))
            .unwrap();
        assert_eq!(sent_ends(&mut rx), std::slice::from_ref(&late.id));
        hello_with(
            &m,
            vec![
                ReportedSession {
                    id: late.id.clone(),
                    status: report("running", None, None),
                    output_end_offset: 0,
                },
                ReportedSession {
                    id: taken.id.clone(),
                    status: report("running", None, None),
                    output_end_offset: 0,
                },
            ],
        );
        assert_eq!(sent_ends(&mut rx), std::slice::from_ref(&late.id));
        assert_eq!(m.get(&late.id).unwrap().status, "failed");
        assert_eq!(m.get(&taken.id).unwrap().status, "running");
    }

    /// A start no report has answered within the deadline has failed, on a
    /// link that is still up too; one its host answered is left alone.
    #[test]
    fn a_start_never_answered_in_time_fails() {
        let (m, _d) = manager();
        let mut rx = online(&m, "hst_A", caps(&[("shell", true)]));
        let late = launch(&m, Some("shell")).unwrap();
        let answered = launch(&m, Some("shell")).unwrap();
        sent_starts(&mut rx);
        m.host_status("hst_A", &answered.id, &report("starting", None, None))
            .unwrap();
        assert!(m.expire_starts(START_ACK_DEADLINE).is_empty());
        assert_eq!(
            m.expire_starts(std::time::Duration::ZERO),
            std::slice::from_ref(&late.id)
        );
        let r = m.get(&late.id).unwrap();
        assert_eq!(
            (r.status.as_str(), r.end_reason.as_deref()),
            ("failed", Some("start_failure"))
        );
        assert_eq!(m.get(&answered.id).unwrap().status, "starting");
        assert!(matches!(
            m.host_status("hst_A", &late.id, &report("starting", None, None)),
            Err(AgentError::Conflict(_))
        ));
    }

    #[test]
    fn a_stale_link_closing_does_not_take_a_newer_one_down() {
        let (m, _d) = manager();
        let (old, _rx1) = m.connect_host("hst_A");
        let (_new, _rx2) = m.connect_host("hst_A");
        m.disconnect_host("hst_A", old);
        assert!(m.is_online("hst_A"));
    }

    /// B-1: a heartbeating host that goes silent is dropped, its sessions
    /// become `unknown` and input is refused; a host that never said it
    /// heartbeats is left alone however quiet it is.
    #[test]
    fn a_silent_heartbeating_host_is_dropped_and_input_refused() {
        let (m, _d) = manager();
        let _rx = online(
            &m,
            "hst_A",
            Capabilities {
                heartbeat: true,
                ..caps(&[("shell", true)])
            },
        );
        let r = launch(&m, Some("shell")).unwrap();
        m.host_status("hst_A", &r.id, &report("running", None, None))
            .unwrap();
        let _old = online(&m, "hst_OLD", caps(&[("shell", true)]));

        assert!(m.reap_silent(std::time::Duration::from_secs(60)).is_empty());
        assert!(m.touch("hst_A"));
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert_eq!(
            m.reap_silent(std::time::Duration::from_millis(10)),
            vec!["hst_A".to_string()]
        );
        assert!(!m.is_online("hst_A"));
        assert!(
            m.is_online("hst_OLD"),
            "an old host was dropped for silence"
        );
        assert!(!m.touch("hst_A"));
        assert_eq!(m.get(&r.id).unwrap().status, "unknown");
        assert!(matches!(m.input(&r.id, b"x"), Err(AgentError::HostOffline)));
    }

    /// S1: a look at a host's workspaces waits for the inventory the look
    /// asked for, so a directory created since the last report is in it.
    #[tokio::test]
    async fn a_refresh_waits_for_the_hosts_fresh_inventory() {
        let (m, _d) = manager();
        let m = std::sync::Arc::new(m);
        let mut rx = online(&m, "hst_A", caps(&[("shell", true)]));
        let looking = {
            let m = m.clone();
            tokio::spawn(async move {
                m.refresh_and_wait("hst_A", std::time::Duration::from_secs(10))
                    .await;
                m.host_live("hst_A").capabilities.unwrap().workspaces
            })
        };
        let cmd = loop {
            if let Ok(cmd) = rx.try_recv() {
                break cmd;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        };
        assert_eq!(cmd.command, Command::Refresh);
        let mut fresh = caps(&[("shell", true)]);
        fresh.workspaces.push("cloned-just-now".into());
        m.inventory("hst_A", fresh).unwrap();
        let seen = tokio::time::timeout(std::time::Duration::from_secs(5), looking)
            .await
            .expect("the look waited past the answer")
            .unwrap();
        assert!(seen.contains(&"cloned-just-now".to_string()), "{seen:?}");
        // Offline: no wait at all.
        tokio::time::timeout(
            std::time::Duration::from_millis(500),
            m.refresh_and_wait("hst_GONE", std::time::Duration::from_secs(10)),
        )
        .await
        .expect("an offline host was waited for");
    }

    #[test]
    fn hello_reconciles_reported_lost_and_replays() {
        let (m, _d) = manager();
        let mut rx = online(&m, "hst_A", caps(&[("shell", true)]));
        let a = launch(&m, Some("shell")).unwrap();
        let b = launch(&m, Some("shell")).unwrap();
        while rx.try_recv().is_ok() {}

        // The host reconnects reporting only `a`, with output the server's
        // cache does not have: `b` is lost, `a` runs on and is replayed.
        let (_, mut rx) = m.connect_host("hst_A");
        m.hello(
            "hst_A",
            Hello {
                capabilities: caps(&[("shell", true)]),
                sessions: vec![ReportedSession {
                    id: a.id.clone(),
                    status: StatusReport {
                        status: "running".into(),
                        exit_code: None,
                        end_reason: None,
                        signal: None,
                        title: None,
                        activity: None,
                        attention: None,
                        attention_source: None,
                        activity_source: None,
                        program_status: None,
                        terminal_answered: None,
                        terminal_scheme_report: None,
                        harness_session: None,
                        mcp_skipped: None,
                        mcp_plugin_local: None,
                        child_workspace: None,
                        terminal_notice: None,
                        terminal_notice_dropped: None,
                    },
                    output_end_offset: 500,
                }],
                last_cmd_seq: 0,
            },
        )
        .unwrap();
        assert_eq!(m.get(&a.id).unwrap().status, "running");
        let lost = m.get(&b.id).unwrap();
        assert_eq!(
            (lost.status.as_str(), lost.end_reason.as_deref()),
            ("failed", Some("lost"))
        );
        let cmd = rx.try_recv().unwrap();
        assert_eq!(
            cmd.command,
            Command::Replay {
                session: a.id.clone(),
                from: 0
            }
        );
    }

    fn report(status: &str, title: Option<&str>, activity: Option<&str>) -> StatusReport {
        StatusReport {
            status: status.into(),
            exit_code: None,
            end_reason: None,
            title: title.map(str::to_owned),
            activity: activity.map(str::to_owned),
            attention: None,
            attention_source: None,
            activity_source: None,
            program_status: None,
            terminal_answered: None,
            terminal_scheme_report: None,
            harness_session: None,
            mcp_skipped: None,
            mcp_plugin_local: None,
            child_workspace: None,
            terminal_notice: None,
            terminal_notice_dropped: None,
            signal: None,
        }
    }

    /// D15 AM42: the title is stored and kept after the end, a null one
    /// changes nothing, and activity shows only while running.
    #[test]
    fn the_agents_title_and_activity_follow_the_host() {
        let (m, _d) = manager();
        let _rx = online(&m, "hst_A", caps(&[("shell", true)]));
        let r = launch(&m, Some("shell")).unwrap();
        assert_eq!((r.title.as_deref(), r.activity.as_deref()), (None, None));

        m.host_status(
            "hst_A",
            &r.id,
            &report("running", Some("Fix the login"), Some("working")),
        )
        .unwrap();
        let got = m.get(&r.id).unwrap();
        assert_eq!(got.title.as_deref(), Some("Fix the login"));
        assert_eq!(got.activity.as_deref(), Some("working"));
        assert_eq!(m.list().unwrap()[0].activity.as_deref(), Some("working"));

        m.host_status("hst_A", &r.id, &report("running", None, Some("idle")))
            .unwrap();
        let got = m.get(&r.id).unwrap();
        assert_eq!(got.title.as_deref(), Some("Fix the login"), "null keeps it");
        assert_eq!(got.activity.as_deref(), Some("idle"));

        m.host_status(
            "hst_A",
            &r.id,
            &report("running", Some("ok\u{7}\u{1b}"), Some("busy")),
        )
        .unwrap();
        let got = m.get(&r.id).unwrap();
        assert_eq!(
            got.title.as_deref(),
            Some("ok"),
            "control characters dropped"
        );
        assert_eq!(got.activity, None, "an unknown activity is none");

        let long = "x".repeat(400);
        m.host_status("hst_A", &r.id, &report("running", Some(&long), None))
            .unwrap();
        assert_eq!(m.get(&r.id).unwrap().title.unwrap().chars().count(), 120);

        m.host_status(
            "hst_A",
            &r.id,
            &report("running", Some("Ship it"), Some("working")),
        )
        .unwrap();
        m.host_status("hst_A", &r.id, &report("completed", None, None))
            .unwrap();
        let ended = m.get(&r.id).unwrap();
        assert_eq!(
            ended.title.as_deref(),
            Some("Ship it"),
            "kept after the end"
        );
        assert_eq!(ended.activity, None);
    }

    /// AM42: a restarted server learns the title from the database and the
    /// activity from the host's `hello`.
    #[test]
    fn a_restart_keeps_the_title_and_hello_restores_activity() {
        let (m, d) = manager();
        let _rx = online(&m, "hst_A", caps(&[("shell", true)]));
        let r = launch(&m, Some("shell")).unwrap();
        m.host_status(
            "hst_A",
            &r.id,
            &report("running", Some("Plan"), Some("working")),
        )
        .unwrap();
        drop(m);

        let m = AgentManager::open(d.path()).unwrap();
        let back = m.get(&r.id).unwrap();
        assert_eq!(
            (back.status.as_str(), back.title.as_deref()),
            ("unknown", Some("Plan"))
        );
        assert_eq!(back.activity, None, "unknown shows no activity");
        let (_, _rx) = m.connect_host("hst_A");
        m.hello(
            "hst_A",
            Hello {
                capabilities: caps(&[("shell", true)]),
                sessions: vec![ReportedSession {
                    id: r.id.clone(),
                    status: report("running", Some("Plan"), Some("idle")),
                    output_end_offset: 0,
                }],
                last_cmd_seq: 0,
            },
        )
        .unwrap();
        let back = m.get(&r.id).unwrap();
        assert_eq!(back.activity.as_deref(), Some("idle"));
    }

    /// AM42 is additive: a database from before it gains the column, and its
    /// sessions read back with no title.
    #[test]
    fn an_old_database_gains_the_title_column() {
        let d = tempdir::TempDir::new("storm-agent").unwrap();
        std::fs::create_dir_all(d.path().join("agent")).unwrap();
        let conn = rusqlite::Connection::open(d.path().join("agent/agent.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE sessions (
                 id TEXT PRIMARY KEY, owner_user_id TEXT NOT NULL, host_id TEXT NOT NULL,
                 workspace TEXT NOT NULL, provider TEXT NOT NULL, provider_kind TEXT NOT NULL,
                 interaction TEXT NOT NULL, provider_fallback TEXT, status TEXT NOT NULL,
                 end_reason TEXT, signal INTEGER, exit_code INTEGER, created_at TEXT NOT NULL,
                 started_at TEXT, ended_at TEXT, last_activity TEXT,
                 egress TEXT NOT NULL DEFAULT 'host', cols INTEGER NOT NULL, rows INTEGER NOT NULL);
             INSERT INTO sessions VALUES ('ags_OLD', 'usr_A', 'hst_A', 'w', 'shell', 'cli',
                 'terminal', NULL, 'completed', NULL, NULL, 0, '2026-10-01T00:00:00Z',
                 NULL, NULL, NULL, 'host', 80, 24);",
        )
        .unwrap();
        drop(conn);
        let m = AgentManager::open(d.path()).unwrap();
        let old = m.get("ags_OLD").unwrap();
        assert_eq!((old.status.as_str(), old.title), ("completed", None));
        drop(m);
        AgentManager::open(d.path()).unwrap();
    }

    /// 138f is additive: a launch row from before it reads back with no role.
    #[test]
    fn an_old_launch_table_gains_the_role_columns() {
        let d = tempdir::TempDir::new("storm-agent").unwrap();
        std::fs::create_dir_all(d.path().join("agent")).unwrap();
        let conn = rusqlite::Connection::open(d.path().join("agent/agent.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE session_launch (
                 session_id TEXT PRIMARY KEY, name TEXT NOT NULL, context_vault_id TEXT,
                 context_note_id TEXT, context_title TEXT, write_vault_id TEXT,
                 created_at TEXT NOT NULL);
             INSERT INTO session_launch VALUES ('ags_OLD', 'plan', 'vlt_P', 'note-plan',
                 'Plan', NULL, '2026-10-01T00:00:00Z');",
        )
        .unwrap();
        drop(conn);
        let m = AgentManager::open(d.path()).unwrap();
        let old = m.launch_of("ags_OLD").unwrap().unwrap();
        assert_eq!(old.role, None);
        assert_eq!(old.context.unwrap().title, "Plan");
        drop(m);
        AgentManager::open(d.path()).unwrap();
    }

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n-not-really-but-the-magic-is-right";

    /// D15 AM46: an image goes to the session's host as a fetch-it command,
    /// only that host can fetch it, and its answer completes the paste.
    #[tokio::test]
    async fn an_image_is_staged_through_the_sessions_host() {
        let (m, _d) = manager();
        let mut rx = online(&m, "hst_A", caps(&[("shell", true)]));
        let _other = online(&m, "hst_B", caps(&[("shell", true)]));
        let r = launch(&m, Some("shell")).unwrap();
        while rx.try_recv().is_ok() {}
        let m = std::sync::Arc::new(m);
        let paste = tokio::spawn({
            let (m, id) = (m.clone(), r.id.clone());
            async move { m.stage_image(&id, Some("image/png"), PNG.to_vec()).await }
        });
        let cmd = loop {
            if let Ok(e) = rx.try_recv() {
                break e.command;
            }
            tokio::task::yield_now().await;
        };
        let Command::TerminalImage {
            session,
            image,
            size,
            blake3: hash,
            ext,
        } = cmd
        else {
            panic!("{cmd:?}")
        };
        assert_eq!(
            (session.as_str(), size, ext.as_str()),
            (r.id.as_str(), PNG.len() as u64, "png")
        );
        assert_eq!(hash, blake3::hash(PNG).to_hex().to_string());
        assert!(matches!(
            m.image_bytes("hst_B", &r.id, &image),
            Err(AgentError::NotYours)
        ));
        assert_eq!(
            m.image_bytes("hst_A", &r.id, &image).unwrap().as_slice(),
            PNG
        );
        m.image_staged(
            "hst_A",
            &r.id,
            &image,
            Ok("/state/sessions/x/inbox/i.png".into()),
        )
        .unwrap();
        let staged = paste.await.unwrap().unwrap();
        assert_eq!(staged.path, "/state/sessions/x/inbox/i.png");
        assert!(
            matches!(
                m.image_bytes("hst_A", &r.id, &image),
                Err(AgentError::NotFound(_))
            ),
            "the bytes are gone once staged"
        );
    }

    #[tokio::test]
    async fn an_image_is_refused_or_fails_honestly() {
        let (m, _d) = manager();
        let _rx = online(&m, "hst_A", caps(&[("shell", true)]));
        let r = launch(&m, Some("shell")).unwrap();
        let big = [PNG, &vec![0; images::MAX_IMAGE_BYTES]].concat();
        assert!(matches!(
            m.stage_image(&r.id, None, big).await,
            Err(AgentError::TooLarge)
        ));
        assert!(matches!(
            m.stage_image(&r.id, None, b"plain text".to_vec()).await,
            Err(AgentError::Unsupported(_))
        ));
        assert!(matches!(
            m.stage_image(&r.id, Some("image/jpeg"), PNG.to_vec()).await,
            Err(AgentError::Unsupported(_))
        ));
        // Nobody answers: the paste times out and nothing stays behind.
        assert!(matches!(
            m.stage_image(&r.id, None, PNG.to_vec()).await,
            Err(AgentError::Timeout)
        ));
        let (generation, _) = m.connect_host("hst_A");
        m.disconnect_host("hst_A", generation);
        assert!(matches!(
            m.stage_image(&r.id, None, PNG.to_vec()).await,
            Err(AgentError::HostOffline)
        ));
    }

    #[tokio::test]
    async fn an_old_host_is_refused_an_image_at_once() {
        let (m, _d) = manager();
        let old = Capabilities {
            version: "0.4.0".into(),
            images: false,
            ..caps(&[("shell", true)])
        };
        let _rx = online(&m, "hst_A", old);
        let r = launch(&m, Some("shell")).unwrap();
        let started = std::time::Instant::now();
        match m.stage_image(&r.id, None, PNG.to_vec()).await {
            Err(AgentError::NoImages(v)) => assert_eq!(v, "0.4.0"),
            other => panic!("expected NoImages, got {other:?}"),
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }

    #[test]
    fn a_0_7_0_host_stages_images_without_saying_so() {
        let with = |version: &str, images: bool| Capabilities {
            version: version.into(),
            images,
            ..caps(&[])
        };
        assert!(with("0.7.0", false).stages_images());
        assert!(with("0.10.2", false).stages_images());
        assert!(with("1.0.0-rc.1", false).stages_images());
        assert!(with("test", true).stages_images());
        assert!(!with("0.4.0", false).stages_images());
        assert!(!with("0.6.1+deb", false).stages_images());
        assert!(!with("", false).stages_images());
        assert!(!with("garbage", false).stages_images());
    }

    #[test]
    fn a_host_may_post_only_for_its_own_sessions() {
        let (m, _d) = manager();
        let _rx = online(&m, "hst_A", caps(&[("shell", true)]));
        let r = launch(&m, Some("shell")).unwrap();
        assert!(matches!(
            m.host_output("hst_B", &r.id, 0, b"x"),
            Err(AgentError::NotYours)
        ));
        m.host_output("hst_A", &r.id, 0, b"hi").unwrap();
        assert_eq!(
            m.read_output(&r.id, 0, 10),
            Read::Data {
                from: 0,
                bytes: b"hi".to_vec()
            }
        );
    }

    #[test]
    fn a_server_restart_makes_live_sessions_unknown() {
        let dir = tempdir::TempDir::new("storm-agent-restart").unwrap();
        let id = {
            let m = AgentManager::open(dir.path()).unwrap();
            let _rx = online(&m, "hst_A", caps(&[("shell", true)]));
            let r = launch(&m, Some("shell")).unwrap();
            m.host_status(
                "hst_A",
                &r.id,
                &StatusReport {
                    status: "running".into(),
                    exit_code: None,
                    end_reason: None,
                    signal: None,
                    title: None,
                    activity: None,
                    attention: None,
                    attention_source: None,
                    activity_source: None,
                    program_status: None,
                    terminal_answered: None,
                    terminal_scheme_report: None,
                    harness_session: None,
                    mcp_skipped: None,
                    mcp_plugin_local: None,
                    child_workspace: None,
                    terminal_notice: None,
                    terminal_notice_dropped: None,
                },
            )
            .unwrap();
            r.id
        };
        let m = AgentManager::open(dir.path()).unwrap();
        assert_eq!(m.get(&id).unwrap().status, "unknown");
    }

    #[test]
    fn revoking_fails_the_hosts_sessions_and_only_ended_ones_dismiss() {
        let (m, _d) = manager();
        let _rx = online(&m, "hst_A", caps(&[("shell", true)]));
        let r = launch(&m, Some("shell")).unwrap();
        assert!(matches!(m.dismiss(&r.id), Err(AgentError::Conflict(_))));
        m.revoke_host("hst_A").unwrap();
        let rec = m.get(&r.id).unwrap();
        assert_eq!(
            (rec.status.as_str(), rec.end_reason.as_deref()),
            ("failed", Some("host_revoked"))
        );
        assert!(!m.is_online("hst_A"));
        m.dismiss(&r.id).unwrap();
        assert!(matches!(m.get(&r.id), Err(AgentError::NotFound(_))));
    }

    #[test]
    fn the_wire_commands_are_the_freezes() {
        let e = Envelope {
            cmd_seq: 7,
            command: Command::Input {
                session: "ags_X".into(),
                data: "aGk=".into(),
            },
        };
        let v = serde_json::to_value(&e).unwrap();
        assert_eq!(v["type"], "terminal.input");
        assert_eq!(v["cmd_seq"], 7);
        let v = serde_json::to_value(Command::Replay {
            session: "s".into(),
            from: 3,
        })
        .unwrap();
        assert_eq!(v["type"], "terminal.replay");

        // A native `start` is byte for byte what it was before token sync.
        let start_with = |provider_credential: Option<String>, model: Option<String>| Envelope {
            cmd_seq: 1,
            command: Command::Start {
                session: "ags_X".into(),
                workspace: "storm".into(),
                provider: "claude-code".into(),
                interaction: "terminal".into(),
                terminal: TerminalSize { cols: 80, rows: 24 },
                mcp: Vec::new(),
                context: false,
                resume: None,
                provider_credential,
                model,
                permission_mode: None,
                spawn: false,
                resumed_from: None,
                child_of: None,
                cwd: None,
                typed_input: None,
                terminal_brightness: None,
                credentials: None,
            },
        };
        let start = |provider_credential| start_with(provider_credential, None);
        assert_eq!(
            serde_json::to_string(&start(None)).unwrap(),
            r#"{"cmd_seq":1,"type":"start","session":"ags_X","workspace":"storm","provider":"claude-code","interaction":"terminal","terminal":{"cols":80,"rows":24}}"#
        );
        let synced = start(Some("claude_subscription_token".into()));
        assert_eq!(
            serde_json::to_string(&synced).unwrap(),
            r#"{"cmd_seq":1,"type":"start","session":"ags_X","workspace":"storm","provider":"claude-code","interaction":"terminal","terminal":{"cols":80,"rows":24},"provider_credential":"claude_subscription_token"}"#
        );
        // 145b: a model, when one is chosen, and no asks (145a).
        assert_eq!(
            serde_json::to_string(&start_with(None, Some("haiku".into()))).unwrap(),
            r#"{"cmd_seq":1,"type":"start","session":"ags_X","workspace":"storm","provider":"claude-code","interaction":"terminal","terminal":{"cols":80,"rows":24},"model":"haiku"}"#
        );
        // 146: a mode other than default, and a spawning parent's flag.
        let mut moded = start(None);
        if let Command::Start {
            permission_mode,
            spawn,
            ..
        } = &mut moded.command
        {
            *permission_mode = Some("accept_edits".into());
            *spawn = true;
        }
        assert_eq!(
            serde_json::to_string(&moded).unwrap(),
            r#"{"cmd_seq":1,"type":"start","session":"ags_X","workspace":"storm","provider":"claude-code","interaction":"terminal","terminal":{"cols":80,"rows":24},"permission_mode":"accept_edits","spawn":true}"#
        );
    }

    #[test]
    fn a_providers_sign_in_is_a_bool_or_absent() {
        let base = serde_json::json!({"id": "codex", "kind": "cli", "available": true});
        let parse = |v: serde_json::Value| {
            let mut cap = base.clone();
            cap["signed_in"] = v;
            serde_json::from_value::<ProviderCap>(cap)
                .unwrap()
                .signed_in
        };
        assert_eq!(
            serde_json::from_value::<ProviderCap>(base.clone())
                .unwrap()
                .signed_in,
            None
        );
        for (wire, want) in [
            (serde_json::json!(true), Some(true)),
            (serde_json::json!(false), Some(false)),
            (serde_json::json!("signed_in"), Some(true)),
            (serde_json::json!("signed_out"), Some(false)),
            (serde_json::json!("unknown"), None),
            (serde_json::json!(null), None),
            (serde_json::json!({"x": 1}), None),
        ] {
            assert_eq!(parse(wire.clone()), want, "{wire}");
        }
        let mut cap: ProviderCap = serde_json::from_value(base).unwrap();
        assert!(
            serde_json::to_value(&cap)
                .unwrap()
                .get("signed_in")
                .is_none()
        );
        cap.signed_in = Some(false);
        assert_eq!(serde_json::to_value(&cap).unwrap()["signed_in"], false);
    }

    #[test]
    fn a_providers_install_fields_round_trip_and_are_absent_when_unknown() {
        let old = r#"{"id":"codex","kind":"cli","interactions":["terminal"],"available":true,"mcp":null}"#;
        let cap: ProviderCap = serde_json::from_str(old).unwrap();
        assert_eq!(
            (cap.version.clone(), cap.source.clone(), cap.latest.clone()),
            (None, None, None)
        );
        let wire = serde_json::to_value(&cap).unwrap();
        for key in [
            "version",
            "source",
            "installable",
            "install_blocked",
            "checksum_verified",
            "latest",
        ] {
            assert!(wire.get(key).is_none(), "{key}: {wire}");
        }

        let new = serde_json::json!({
            "id": "cursor", "kind": "cli", "interactions": ["terminal"], "available": true,
            "version": "2026.10.1", "source": "storm", "installable": true,
            "checksum_verified": false, "latest": "2026.10.2",
        });
        let cap: ProviderCap = serde_json::from_value(new.clone()).unwrap();
        assert_eq!(cap.source.as_deref(), Some("storm"));
        assert_eq!(cap.checksum_verified, Some(false));
        assert_eq!(
            serde_json::from_value::<ProviderCap>(serde_json::to_value(&cap).unwrap()).unwrap(),
            cap
        );
        let mut expected = new;
        expected["mcp"] = serde_json::Value::Null;
        // The server's own (153-S3), filled in for the hosts list only.
        expected["login_command"] = serde_json::Value::Null;
        assert_eq!(serde_json::to_value(&cap).unwrap(), expected);

        let blocked: ProviderCap = serde_json::from_value(serde_json::json!({
            "id": "codex", "kind": "cli", "available": false,
            "installable": false, "install_blocked": "no_node",
        }))
        .unwrap();
        assert_eq!(blocked.install_blocked.as_deref(), Some("no_node"));

        let caps: Capabilities = serde_json::from_str("{}").unwrap();
        assert!(!caps.agent_install);
        let caps: Capabilities = serde_json::from_str(r#"{"agent_install":true}"#).unwrap();
        assert!(caps.agent_install);
    }

    /// G-135-3 on the server (135d): a host that says nothing, says null,
    /// or says something this server does not know is never `verified`,
    /// and its `hello` is still taken.
    #[test]
    fn identity_fails_closed_and_an_old_host_is_unavailable_old_host() {
        let parse = |caps: serde_json::Value| -> Identity {
            serde_json::from_value::<Capabilities>(caps)
                .unwrap()
                .identity
        };
        let old_host = Identity {
            state: "unavailable".into(),
            mechanism: None,
            reason: Some("old_host".into()),
        };
        assert_eq!(parse(serde_json::json!({})), old_host);
        assert_eq!(parse(serde_json::json!({"identity": null})), old_host);
        for odd in [
            serde_json::json!({"state": "VERIFIED"}),
            serde_json::json!({"state": "trusted", "mechanism": "so_peerpidfd"}),
            serde_json::json!("verified"),
            serde_json::json!({"mechanism": "so_peerpidfd"}),
        ] {
            let i = parse(serde_json::json!({"identity": odd}));
            assert!(!i.verified(), "{odd}");
            assert_eq!(i.reason.as_deref(), Some("unrecognised"), "{odd}");
        }
        let v = parse(serde_json::json!({"identity":
            {"state": "verified", "mechanism": "so_peerpidfd", "reason": null}}));
        assert!(v.verified());
        assert_eq!(v.mechanism.as_deref(), Some("so_peerpidfd"));
        let w =
            parse(serde_json::json!({"identity": {"state": "unsupported", "reason": "windows"}}));
        assert_eq!(
            (w.state.as_str(), w.reason.as_deref()),
            ("unsupported", Some("windows"))
        );
        let long = parse(serde_json::json!({"identity":
            {"state": "unavailable", "reason": "é".repeat(100)}}));
        assert!(long.reason.unwrap().len() <= IDENTITY_WORD_MAX);
        // Always all three keys on the way out, as the host sends them.
        assert_eq!(
            serde_json::to_value(&old_host).unwrap(),
            serde_json::json!({"state": "unavailable", "mechanism": null, "reason": "old_host"})
        );
    }

    #[test]
    fn a_hosts_identity_is_kept_while_it_is_away_and_its_link_wins() {
        let (m, _d) = manager();
        assert_eq!(m.host_label(HostLabel::Identity, "hst_A").unwrap(), None);
        let verified = Identity {
            state: "verified".into(),
            mechanism: Some("so_peerpidfd".into()),
            reason: None,
        };
        let (generation, _rx) = m.connect_host("hst_A");
        m.hello(
            "hst_A",
            Hello {
                capabilities: Capabilities {
                    identity: verified.clone(),
                    ..caps(&[("shell", true)])
                },
                sessions: Vec::new(),
                last_cmd_seq: 0,
            },
        )
        .unwrap();
        assert!(m.host_verified("hst_A"));
        m.inventory("hst_A", caps(&[("shell", true)])).unwrap();
        assert!(!m.host_verified("hst_A"));
        assert_eq!(
            m.host_label(HostLabel::Identity, "hst_A").unwrap(),
            Some(Identity::default())
        );
        m.inventory(
            "hst_A",
            Capabilities {
                identity: verified.clone(),
                ..caps(&[("shell", true)])
            },
        )
        .unwrap();
        m.disconnect_host("hst_A", generation);
        assert!(!m.host_verified("hst_A"), "an offline host checks nothing");
        assert_eq!(
            m.host_label(HostLabel::Identity, "hst_A").unwrap(),
            Some(verified)
        );
    }

    /// 135-2 as-built 4: a new link carries the old one's capabilities over,
    /// but its identity says nothing until the link itself reports.
    #[test]
    fn a_copied_identity_is_not_verified_until_the_link_reports() {
        let (m, _d) = manager();
        let verified = Capabilities {
            identity: Identity {
                state: "verified".into(),
                mechanism: Some("so_peerpidfd".into()),
                reason: None,
            },
            ..caps(&[("shell", true)])
        };
        m.connect_host("hst_A");
        m.inventory("hst_A", verified.clone()).unwrap();
        assert!(m.host_verified("hst_A"));
        m.connect_host("hst_A");
        assert!(
            m.host_live("hst_A").capabilities.is_some(),
            "carried over for views"
        );
        assert!(!m.host_verified("hst_A"));
        m.inventory("hst_A", verified).unwrap();
        assert!(m.host_verified("hst_A"));
    }

    /// 136j, read as 135-2 reads `identity`: an old host is
    /// `unavailable: old_host`, and nothing this server does not know is
    /// ever `verified`.
    #[test]
    fn isolation_fails_closed_and_an_old_host_is_unavailable_old_host() {
        let parse = |caps: serde_json::Value| -> Isolation {
            serde_json::from_value::<Capabilities>(caps)
                .unwrap()
                .isolation
        };
        let old_host = Isolation::default();
        assert_eq!(old_host.reason.as_deref(), Some("old_host"));
        assert_eq!(parse(serde_json::json!({})), old_host);
        assert_eq!(parse(serde_json::json!({"isolation": null})), old_host);
        // `identity` verified says nothing about isolation.
        assert_eq!(
            parse(serde_json::json!({"identity": {"state": "verified"}})),
            old_host
        );
        for odd in [
            serde_json::json!({"state": "VERIFIED"}),
            serde_json::json!({"state": "isolated", "mechanism": "systemd_units"}),
            serde_json::json!(true),
            serde_json::json!({"mechanism": "systemd_units"}),
        ] {
            let i = parse(serde_json::json!({"isolation": odd}));
            assert!(!i.verified(), "{odd}");
            assert_eq!(i.reason.as_deref(), Some("unrecognised"), "{odd}");
        }
        let v = parse(serde_json::json!({"isolation":
            {"state": "verified", "mechanism": "systemd_units", "reason": null}}));
        assert!(v.verified());
        let off = parse(serde_json::json!({"isolation":
            {"state": "unavailable", "mechanism": null, "reason": "off"}}));
        assert_eq!(off.reason.as_deref(), Some("off"));
    }

    /// `host_isolated` is the live link's alone: verified only while a
    /// link says so, never offline whatever was stored, and the
    /// stored copy only labels views.
    #[test]
    fn a_hosts_isolation_is_its_live_links_and_kept_for_its_views() {
        let (m, _d) = manager();
        assert!(!m.host_isolated("hst_A"));
        assert_eq!(m.host_label(HostLabel::Isolation, "hst_A").unwrap(), None);
        let verified = Isolation {
            state: "verified".into(),
            mechanism: Some("systemd_units".into()),
            reason: None,
        };
        let (generation, _rx) = m.connect_host("hst_A");
        m.hello(
            "hst_A",
            Hello {
                capabilities: Capabilities {
                    isolation: verified.clone(),
                    ..caps(&[("shell", true)])
                },
                sessions: Vec::new(),
                last_cmd_seq: 0,
            },
        )
        .unwrap();
        assert!(m.host_isolated("hst_A"));
        assert!(!m.host_verified("hst_A"), "identity is its own");
        // A downgrade in the inventory takes effect at once.
        let down = Isolation {
            state: "unavailable".into(),
            mechanism: Some("systemd_units".into()),
            reason: Some("no_passt".into()),
        };
        m.inventory(
            "hst_A",
            Capabilities {
                isolation: down.clone(),
                ..caps(&[("shell", true)])
            },
        )
        .unwrap();
        assert!(!m.host_isolated("hst_A"));
        m.inventory(
            "hst_A",
            Capabilities {
                isolation: verified.clone(),
                ..caps(&[("shell", true)])
            },
        )
        .unwrap();
        m.disconnect_host("hst_A", generation);
        assert!(
            !m.host_isolated("hst_A"),
            "an offline host isolates nothing new"
        );
        assert_eq!(
            m.host_label(HostLabel::Isolation, "hst_A").unwrap(),
            Some(verified)
        );
        let (_g, _rx) = m.connect_host("hst_B");
        m.hello(
            "hst_B",
            Hello {
                capabilities: Capabilities {
                    isolation: Isolation {
                        state: "unsupported".into(),
                        mechanism: None,
                        reason: Some("windows".into()),
                    },
                    ..caps(&[("shell", true)])
                },
                sessions: Vec::new(),
                last_cmd_seq: 0,
            },
        )
        .unwrap();
        assert!(!m.host_isolated("hst_B"));
        assert_eq!(
            m.host_label(HostLabel::Isolation, "hst_B")
                .unwrap()
                .unwrap()
                .state,
            IDENTITY_UNSUPPORTED
        );
    }

    /// 151: a host's `execution` is kept while it is offline; an old host
    /// that never said has none, and one that stops saying is old again.
    #[test]
    fn a_hosts_execution_is_kept_offline_and_an_old_host_has_none() {
        let (m, _d) = manager();
        assert_eq!(m.host_execution("hst_A").unwrap(), None);
        let hello: Hello = serde_json::from_value(serde_json::json!({
            "version": "test",
            "execution": {"account": "storm-runtime", "isolation": "off", "later": 1},
        }))
        .unwrap();
        let said = Execution {
            account: Some("storm-runtime".into()),
            isolation: "off".into(),
        };
        let (generation, _rx) = m.connect_host("hst_A");
        m.hello("hst_A", hello).unwrap();
        assert_eq!(m.host_execution("hst_A").unwrap(), Some(said.clone()));
        m.disconnect_host("hst_A", generation);
        assert_eq!(m.host_execution("hst_A").unwrap(), Some(said), "kept");
        let (generation, _rx) = m.connect_host("hst_A");
        m.inventory("hst_A", caps(&[("shell", true)])).unwrap();
        m.disconnect_host("hst_A", generation);
        assert_eq!(m.host_execution("hst_A").unwrap(), None, "old again");

        let (_g, _rx) = m.connect_host("hst_B");
        m.hello(
            "hst_B",
            serde_json::from_value(serde_json::json!({"version": "old"})).unwrap(),
        )
        .unwrap();
        assert_eq!(m.host_execution("hst_B").unwrap(), None);
        let odd: Capabilities =
            serde_json::from_value(serde_json::json!({"execution": "root"})).unwrap();
        assert_eq!(odd.execution, None, "malformed is not said");
    }

    /// 151: a session's first `running` keeps who it ran as; what its host
    /// says later never replaces it.
    #[test]
    fn a_sessions_ran_as_is_its_first_running_only() {
        let (m, _d) = manager();
        let verified = Isolation {
            state: "verified".into(),
            mechanism: Some("systemd_units".into()),
            reason: None,
        };
        let _rx = online(
            &m,
            "hst_A",
            Capabilities {
                isolation: verified.clone(),
                execution: Some(Execution {
                    account: Some("storm-runtime".into()),
                    isolation: "per-session".into(),
                }),
                ..caps(&[("shell", true)])
            },
        );
        let r = launch(&m, Some("shell")).unwrap();
        assert_eq!(m.ran_as_of(&r.id).unwrap(), None, "not yet running");
        m.host_status("hst_A", &r.id, &report("running", None, None))
            .unwrap();
        let first = RanAs {
            account: Some("storm-runtime".into()),
            isolation: verified,
            identity: Identity::default(),
        };
        assert_eq!(m.ran_as_of(&r.id).unwrap(), Some(first.clone()));
        m.inventory("hst_A", caps(&[("shell", true)])).unwrap();
        m.host_status("hst_A", &r.id, &report("running", None, Some("idle")))
            .unwrap();
        m.store
            .lock()
            .unwrap()
            .record_ran_as(
                &r.id,
                &RanAs {
                    account: None,
                    ..first.clone()
                },
                "later",
            )
            .unwrap();
        assert_eq!(m.ran_as_of(&r.id).unwrap(), Some(first), "written once");
        m.store.lock().unwrap().delete(&r.id).unwrap();
        assert_eq!(m.ran_as_of(&r.id).unwrap(), None, "dismissal takes it");
    }

    #[test]
    fn agent_install_is_its_wire_command() {
        let e = Envelope {
            cmd_seq: 3,
            command: Command::AgentInstall {
                job: "agj_X".into(),
                agent: "codex".into(),
                op: "install".into(),
            },
        };
        assert_eq!(
            serde_json::to_string(&e).unwrap(),
            r#"{"cmd_seq":3,"type":"agent.install","job":"agj_X","agent":"codex","op":"install"}"#
        );
        assert_eq!(e.command.session(), None);
    }

    fn install_caps() -> Capabilities {
        let mut c = caps(&[("claude-code", true), ("shell", true)]);
        c.agent_install = true;
        let cap = |id: &str, source: Option<&str>, installable: bool, blocked: Option<&str>| {
            ProviderCap {
                id: id.into(),
                kind: "cli".into(),
                interactions: vec!["terminal".into()],
                available: source.is_some(),
                mcp: None,
                version: source.map(|_| "1.0.0".into()),
                source: source.map(Into::into),
                installable: Some(installable),
                install_blocked: blocked.map(Into::into),
                checksum_verified: None,
                latest: None,
                login_command: None,
                signed_in: None,
            }
        };
        c.providers[0].source = Some("storm".into());
        c.providers.extend([
            cap("codex", None, false, Some("no_node")),
            cap("cursor", None, false, Some("we were told: rm -rf")),
            cap("opencode", Some("system"), true, None),
            cap("command-code", Some("storm"), true, None),
        ]);
        c
    }

    fn refusal(r: AgentResult<jobs::AgentJob>) -> String {
        match r {
            Err(AgentError::Conflict(c)) | Err(AgentError::BadRequest(c)) => c,
            Err(AgentError::HostOffline) => "offline".into(),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn an_install_is_refused_with_its_code() {
        let (m, _dir) = manager();
        let start = |agent: &str, op: &str| m.start_agent_job("hst_A", agent, op, "usr_1");
        assert_eq!(refusal(start("codex", "install")), "offline");

        let mut old = install_caps();
        old.agent_install = false;
        let _link = online(&m, "hst_A", old);
        assert_eq!(refusal(start("codex", "install")), "host_too_old");

        m.inventory("hst_A", install_caps()).unwrap();
        assert_eq!(refusal(start("vim", "install")), "unknown_agent");
        assert_eq!(refusal(start("shell", "install")), "unknown_agent");
        assert_eq!(refusal(start("codex", "upgrade")), "unknown_op");
        assert_eq!(refusal(start("codex", "install")), "no_node");
        assert_eq!(refusal(start("codex", "update")), "no_node");
        assert_eq!(refusal(start("cursor", "install")), "install_blocked");
        assert_eq!(refusal(start("opencode", "remove")), "not_managed");
        assert_eq!(refusal(start("codex", "remove")), "not_managed");

        launch(&m, Some("claude-code")).unwrap();
        assert_eq!(refusal(start("claude-code", "remove")), "agent_in_use");

        start("command-code", "update").unwrap();
        assert_eq!(refusal(start("command-code", "remove")), "busy");
        start("opencode", "update").unwrap();
        assert_eq!(refusal(start("claude-code", "update")), "busy");
    }

    #[test]
    fn a_job_goes_to_its_host_and_only_that_host_reports_it() {
        let (m, _dir) = manager();
        let mut link = online(&m, "hst_A", install_caps());
        let _other = online(&m, "h2", install_caps());
        let job = m
            .start_agent_job("hst_A", "command-code", "remove", "usr_1")
            .unwrap();
        assert_eq!(job.state, jobs::JobState::Queued);
        assert!(job.id.starts_with("agj_"));
        let sent = link.try_recv().unwrap();
        assert_eq!(
            sent.command,
            Command::AgentInstall {
                job: job.id.clone(),
                agent: "command-code".into(),
                op: "remove".into(),
            }
        );
        assert!(matches!(
            m.agent_job("h2", &job.id),
            Err(AgentError::NotFound(_))
        ));
        assert!(matches!(
            m.report_agent_job("h2", &job.id, jobs::Report::Done(None)),
            Err(AgentError::NotFound(_))
        ));
        let done = m
            .report_agent_job("hst_A", &job.id, jobs::Report::Done(None))
            .unwrap()
            .unwrap();
        assert_eq!(done.user_id.as_deref(), Some("usr_1"));
        assert_eq!(
            m.agent_job("hst_A", &job.id).unwrap().state,
            jobs::JobState::Done
        );
    }

    #[test]
    fn a_job_that_could_not_be_sent_is_not_kept() {
        let (m, _dir) = manager();
        let link = online(&m, "h1", install_caps());
        drop(link);
        assert_eq!(
            refusal(m.start_agent_job("h1", "opencode", "update", "usr_1")),
            "offline"
        );
        // Nothing holds the agent busy.
        let _link = online(&m, "h1", install_caps());
        m.start_agent_job("h1", "opencode", "update", "usr_1")
            .unwrap();
    }

    #[test]
    fn a_review_counts_commits_and_what_there_is_to_take() {
        use serde_json::json;
        let commit = json!({"id": "c", "subject": "s"});
        assert_eq!(
            super::review_counts(&json!({"mode": "clone", "commits": [commit, commit],
                "files": [{"path": "a"}], "omitted": {"commits": 3}})),
            Some((Some(5), 5))
        );
        assert_eq!(
            super::review_counts(&json!({"mode": "clone", "commits": [], "files": []})),
            Some((Some(0), 0)),
            "nothing to take"
        );
        assert_eq!(
            super::review_counts(&json!({"mode": "scratch", "files": [{"path": "a"}],
                "file_count": 12})),
            Some((None, 12))
        );
        assert_eq!(super::review_counts(&json!({"error": "x"})), None);
    }
}
