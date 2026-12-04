//! Decision 165, slice 165-4: what a host may pull for a running session of
//! kind `secret`, and the session-made `generate`. The host-tier routes are
//! `GET /v1/runtime/sessions/{id}/credentials/secret/{name}`, `GET
//! …/credential-sets/{set}` and `POST …/credentials/secret`. Every check goes
//! through `credentials::session_in_scope`; a value appears in a response
//! and nowhere else (no event, no log).

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use serde::Serialize;
use serde::ser::SerializeStruct;
use serde_json::{Map, Value};

use super::credentials::{session_cwd, session_in_scope};
use super::gateway_store;
use crate::agent::store::SessionRecord;
use crate::api::Shared;
use crate::auth::hosts::Host;
use crate::gateway::credentials::{
    self as cred, Binding, Generate, Kind, Row, Scope, ValueIn, event, seal_kind, status,
};
use crate::gateway::provider::{Code, Secret};

pub const REFUSALS_PER_WINDOW: u32 = 20;
const REFUSAL_WINDOW: Duration = Duration::from_secs(60);
const MAX_TRACKED: usize = 20_000;
pub const MAX_GENERATE_BODY: usize = 4 * 1024;
/// How many credentials the sessions under one root session may generate.
pub const GENERATE_PER_ROOT: u32 = 20;
/// What a host sends: whether it can prove who connects to its socket.
pub const IDENTITY_HEADER: &str = "x-storm-identity";

/// How many `place --ssh` a session may start a minute.
pub const PLACES_PER_WINDOW: u32 = 10;

#[derive(Default)]
struct Ledger {
    used: HashSet<(String, String)>,
    refusals: HashMap<String, (Instant, u32)>,
    places: HashMap<String, (Instant, u32)>,
    destinations: HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>,
}

/// What the pull routes remember: which credentials a session already used
/// (one `credential_used` row each) and how many refusals it has had lately.
/// Server state, bounded: a full table starts over.
#[derive(Default)]
pub struct Guard(Mutex<Ledger>);

impl Guard {
    fn ledger(&self) -> std::sync::MutexGuard<'_, Ledger> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// True the first time a session uses a credential.
    fn first_use(&self, session: &str, credential: &str) -> bool {
        let mut g = self.ledger();
        if g.used.len() >= MAX_TRACKED {
            g.used.clear();
        }
        g.used.insert((session.to_string(), credential.to_string()))
    }

    /// The lock one destination's placements take turns on, so two writes to
    /// one file never interleave. Idle entries are dropped when the table fills.
    pub(super) fn destination_lock(
        &self,
        destination: &str,
    ) -> std::sync::Arc<tokio::sync::Mutex<()>> {
        let mut g = self.ledger();
        if g.destinations.len() >= MAX_TRACKED {
            g.destinations
                .retain(|_, l| std::sync::Arc::strong_count(l) > 1);
        }
        g.destinations
            .entry(destination.to_string())
            .or_default()
            .clone()
    }

    /// Counts one placement; `false` once the window's allowance is spent.
    pub(super) fn place_allowed(&self, session: &str) -> bool {
        let mut g = self.ledger();
        if g.places.len() >= MAX_TRACKED {
            g.places.clear();
        }
        let now = Instant::now();
        let slot = g.places.entry(session.to_string()).or_insert((now, 0));
        if now.duration_since(slot.0) >= REFUSAL_WINDOW {
            *slot = (now, 0);
        }
        slot.1 += 1;
        slot.1 <= PLACES_PER_WINDOW
    }

    /// Whether one more refusal row may be written for this session now. The
    /// refusal itself is never skipped, only its audit row once past the cap.
    fn refusal_budget(&self, session: &str) -> bool {
        let mut g = self.ledger();
        if g.refusals.len() >= MAX_TRACKED {
            g.refusals.clear();
        }
        let now = Instant::now();
        let slot = g.refusals.entry(session.to_string()).or_insert((now, 0));
        if now.duration_since(slot.0) >= REFUSAL_WINDOW {
            *slot = (now, 0);
        }
        slot.1 += 1;
        slot.1 <= REFUSALS_PER_WINDOW
    }
}

pub(super) fn internal(e: impl std::fmt::Display) -> Code {
    Code::internal_in("credentials", e)
}

pub(super) fn record(auth_db: &crate::auth::AuthDb, name: &str, user: Option<&str>, detail: Value) {
    let at = crate::index::now_rfc3339();
    if let Err(e) = auth_db.record_event(name, user, None, &at, &detail.to_string()) {
        tracing::warn!(error = %e, event = name, "could not record a credential security event");
    }
}

/// A refusal: a stable code, and a `credential_refused` row naming the
/// session, host, credential name (when well formed) and reason.
pub(super) async fn refuse(
    state: &Shared,
    host: &Host,
    session: &str,
    name: Option<&str>,
    status: StatusCode,
    code: &'static str,
) -> Code {
    refuse_why(state, host, session, name, status, code, None).await
}

/// As [`refuse`], with a fixed-vocabulary detail (never remote text).
pub(super) async fn refuse_why(
    state: &Shared,
    host: &Host,
    session: &str,
    name: Option<&str>,
    status: StatusCode,
    code: &'static str,
    why: Option<&'static str>,
) -> Code {
    if state.gateway.secret_guard.refusal_budget(session) {
        let auth_db = state.auth_db.lock().await;
        let mut detail = serde_json::json!({"session": session, "host": host.id,
                                            "reason": code, "kind": "secret"});
        if let Some(name) = name.filter(|n| cred::valid_name(n) || cred::valid_set_name(n)) {
            detail["name"] = Value::String(name.to_string());
        }
        if let Some(why) = why {
            detail["why"] = Value::String(why.to_string());
        }
        record(&auth_db, event::REFUSED, None, detail);
    }
    let refusal = Code::new(status, code);
    let text = match why {
        Some(why) => format!("{} ({why})", reason_text(code)),
        None => reason_text(code).to_string(),
    };
    match name.filter(|n| cred::valid_name(n) || cred::valid_set_name(n)) {
        Some(n) => refusal.with_message(format!("{n}: {text}")),
        None => refusal.with_message(text),
    }
}

fn reason_text(code: &str) -> &'static str {
    match code {
        "not_in_scope" => "no such credential is in scope for this session",
        "wrong_kind" => "it is not a secret, so it cannot be passed to a command",
        "needs_value" => "it has no readable value: set it again in Settings",
        "not_your_session" => "no such session on this host",
        "session_not_running" => "the session is not running",
        "identity_unverified" => {
            "this host cannot prove who connects to it, so a workspace-scoped secret is not served: widen its scope to this host or turn on isolation"
        }
        "set_partly_out_of_scope" => "some of its members are not in scope, so none is served",
        "generate_limit" => "this session tree has made as many credentials as an agent may",
        "no_workspace" => "the session's workspace is not known, so a scoped secret cannot be made",
        "name_taken" => "a credential with that name already exists",
        "no_ssh_credential" => {
            "no ssh credential in scope lists that host (a non-default port is written [host]:port in its allowed hosts)"
        }
        "host_key_not_allowed" => "the host's key is not one the ssh credential allows",
        "connect_failed" => "could not connect to the host",
        "auth_failed" => "the host did not accept the ssh credential for that user",
        "remote_failed" => "the write on the host failed",
        "value_unquotable" => "the value cannot be written with that --quote",
        "bad_target" => "not a user@host[:port]:/absolute/path target",
        "ssh_client_missing" => "this Storm server has no ssh client installed (openssh-client)",
        "rate_limited" => "too many placements from this session; try again in a minute",
        _ => "refused",
    }
}

pub(super) struct Entered {
    pub(super) session: SessionRecord,
    pub(super) caps: Option<crate::agent::Capabilities>,
}

/// The session must be this host's and running.
pub(super) async fn enter(
    state: &Shared,
    host: &Host,
    session_id: &str,
    name: Option<&str>,
) -> Result<Entered, Code> {
    let found = state
        .agent
        .get(session_id)
        .ok()
        .filter(|s| s.host_id == host.id);
    let session = match found {
        Some(s) => s,
        None => {
            return Err(refuse(
                state,
                host,
                session_id,
                name,
                StatusCode::NOT_FOUND,
                "not_your_session",
            )
            .await);
        }
    };
    if session.status != "running" {
        return Err(refuse(
            state,
            host,
            session_id,
            name,
            StatusCode::CONFLICT,
            "session_not_running",
        )
        .await);
    }
    let caps = state.agent.host_live(&host.id).capabilities;
    Ok(Entered { session, caps })
}

pub(super) fn open(state: &Shared, row: &Row) -> Option<Secret> {
    let plain = state
        .gateway
        .keys
        .open(&row.id, &seal_kind(Kind::Secret.as_str()), &row.sealed)
        .ok()?;
    String::from_utf8(plain.expose().to_vec())
        .ok()
        .map(Secret::new)
}

/// One secret's value, opened for a pull.
pub struct Pulled {
    pub name: String,
    pub value: Secret,
}

impl Serialize for Pulled {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut out = s.serialize_struct("Pulled", 3)?;
        out.serialize_field("name", &self.name)?;
        out.serialize_field("kind", Kind::Secret.as_str())?;
        out.serialize_field("value", self.value.expose())?;
        out.end()
    }
}

impl std::fmt::Debug for Pulled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Pulled({})", self.name)
    }
}

#[derive(Debug, Serialize)]
pub struct PulledSet {
    pub set: String,
    pub members: Vec<Pulled>,
}

pub(super) async fn used(state: &Shared, host: &Host, entered: &Entered, row: &Row) {
    if !state
        .gateway
        .secret_guard
        .first_use(&entered.session.id, &row.id)
    {
        return;
    }
    let auth_db = state.auth_db.lock().await;
    record(
        &auth_db,
        event::USED,
        Some(&entered.session.owner_user_id),
        serde_json::json!({"id": row.id, "name": row.name, "kind": row.kind,
                           "fingerprint": row.fingerprint,
                           "session": entered.session.id, "host": host.id}),
    );
}

/// Opens one in-scope secret by name for an entered session.
async fn pull_in(
    state: &Shared,
    host: &Host,
    entered: &Entered,
    in_scope: &[cred::InScope],
    name: &str,
    verified: bool,
) -> Result<Pulled, Code> {
    let session = &entered.session.id;
    let Some(found) = in_scope.iter().find(|c| c.name == name) else {
        return Err(refuse(
            state,
            host,
            session,
            Some(name),
            StatusCode::NOT_FOUND,
            "not_in_scope",
        )
        .await);
    };
    if found.kind != Kind::Secret {
        return Err(refuse(
            state,
            host,
            session,
            Some(name),
            StatusCode::CONFLICT,
            "wrong_kind",
        )
        .await);
    }
    let row = gateway_store(state)
        .user_credential_by_name(name)
        .map_err(internal)?;
    let Some(row) = row.filter(|r| r.kind() == Some(Kind::Secret)) else {
        return Err(refuse(
            state,
            host,
            session,
            Some(name),
            StatusCode::NOT_FOUND,
            "not_in_scope",
        )
        .await);
    };
    if row.scope_kind == "workspaces" && !verified {
        return Err(refuse(
            state,
            host,
            session,
            Some(name),
            StatusCode::FORBIDDEN,
            "identity_unverified",
        )
        .await);
    }
    let Some(value) = open(state, &row) else {
        let at = crate::index::now_rfc3339();
        let _ = gateway_store(state).mark_user_credential_needs_value(&row.id, &at);
        return Err(refuse(
            state,
            host,
            session,
            Some(name),
            StatusCode::CONFLICT,
            "needs_value",
        )
        .await);
    };
    used(state, host, entered, &row).await;
    Ok(Pulled {
        name: row.name,
        value,
    })
}

pub(super) fn scope_of(
    state: &Shared,
    entered: &Entered,
    host: &Host,
) -> Result<(Vec<cred::InScope>, Vec<cred::SetInScope>), Code> {
    session_in_scope(state, &entered.session.id, &host.id, entered.caps.as_ref()).map_err(internal)
}

/// `GET …/credentials/secret/{name}`.
pub async fn pull_secret(
    state: &Shared,
    host: &Host,
    session_id: &str,
    name: &str,
    verified: bool,
) -> Result<Pulled, Code> {
    let entered = enter(state, host, session_id, Some(name)).await?;
    if !cred::valid_name(name) {
        return Err(refuse(
            state,
            host,
            session_id,
            Some(name),
            StatusCode::NOT_FOUND,
            "not_in_scope",
        )
        .await);
    }
    let (found, _) = scope_of(state, &entered, host)?;
    pull_in(state, host, &entered, &found, name, verified).await
}

/// `GET …/credential-sets/{set}`: every member, or nothing. A set with a
/// member this session may not use is refused whole, never trimmed.
pub async fn pull_set(
    state: &Shared,
    host: &Host,
    session_id: &str,
    set: &str,
    verified: bool,
) -> Result<PulledSet, Code> {
    if !cred::valid_set_name(set) {
        enter(state, host, session_id, None).await?;
        return Err(refuse(
            state,
            host,
            session_id,
            None,
            StatusCode::NOT_FOUND,
            "not_in_scope",
        )
        .await);
    }
    let entered = enter(state, host, session_id, Some(set)).await?;
    let (found, _) = scope_of(state, &entered, host)?;
    let members: Vec<String> = {
        let store = gateway_store(state);
        let row = store.credential_set(set).map_err(internal)?;
        let names = store.credential_names().map_err(internal)?;
        row.map(|r| {
            r.members
                .iter()
                .filter_map(|id| names.get(id).cloned())
                .collect()
        })
        .unwrap_or_default()
    };
    let usable = members
        .iter()
        .filter(|m| {
            found
                .iter()
                .any(|c| &c.name == *m && c.kind == Kind::Secret)
        })
        .count();
    if usable == 0 {
        return Err(refuse(
            state,
            host,
            session_id,
            Some(set),
            StatusCode::NOT_FOUND,
            "not_in_scope",
        )
        .await);
    }
    if usable < members.len() {
        return Err(refuse(
            state,
            host,
            session_id,
            Some(set),
            StatusCode::CONFLICT,
            "set_partly_out_of_scope",
        )
        .await);
    }
    let mut out = Vec::new();
    for name in &members {
        out.push(pull_in(state, host, &entered, &found, name, verified).await?);
    }
    Ok(PulledSet {
        set: set.to_string(),
        members: out,
    })
}

#[derive(Debug, Serialize)]
pub struct Generated {
    pub name: String,
    pub fingerprint: String,
}

struct GenerateBody {
    name: String,
    spec: Generate,
    description: String,
}

impl GenerateBody {
    fn parse(bytes: &[u8]) -> Result<Self, Code> {
        let bad = |c: &'static str| Code::bad_request(c);
        let Ok(Value::Object(mut map)) = serde_json::from_slice::<Value>(bytes) else {
            return Err(bad("bad_request_body"));
        };
        if map
            .keys()
            .any(|k| !matches!(k.as_str(), "name" | "length" | "charset" | "description"))
        {
            return Err(bad("bad_request_body"));
        }
        let name = match map.remove("name") {
            Some(Value::String(n)) if cred::valid_name(&n) => n,
            _ => return Err(bad("bad_name")),
        };
        let mut spec = Map::new();
        for key in ["length", "charset"] {
            if let Some(v) = map.remove(key).filter(|v| !v.is_null()) {
                spec.insert(key.into(), v);
            }
        }
        let spec = Generate::parse(&Value::Object(spec))?;
        let description = match map.remove("description") {
            None | Some(Value::Null) => String::new(),
            Some(v) => cred::parse_description(&v)?,
        };
        Ok(Self {
            name,
            spec,
            description,
        })
    }
}

/// `POST …/credentials/secret`: a new secret scoped to the session's
/// workspace. The value is made here and never leaves the server.
pub async fn generate(
    state: &Shared,
    host: &Host,
    session_id: &str,
    body: &[u8],
    verified: bool,
) -> Result<Generated, Code> {
    let entered = enter(state, host, session_id, None).await?;
    let body = GenerateBody::parse(body)?;
    let requested = body.name.clone();
    let name = Some(requested.as_str());
    if !verified {
        return Err(refuse(
            state,
            host,
            session_id,
            name,
            StatusCode::FORBIDDEN,
            "identity_unverified",
        )
        .await);
    }
    let root = state
        .agent
        .root_session(session_id)
        .unwrap_or_else(|_| session_id.to_string());
    let made = gateway_store(state)
        .created_under_root(&root)
        .map_err(internal)?;
    if made >= GENERATE_PER_ROOT {
        return Err(refuse(
            state,
            host,
            session_id,
            name,
            StatusCode::CONFLICT,
            "generate_limit",
        )
        .await);
    }
    let workspace = state
        .agent
        .root_session(session_id)
        .ok()
        .and_then(|root| session_cwd(state, &root, entered.caps.as_ref()))
        .and_then(|cwd| cred::normalise_abs(&cwd));
    let Some(workspace) = workspace else {
        return Err(refuse(
            state,
            host,
            session_id,
            name,
            StatusCode::CONFLICT,
            "no_workspace",
        )
        .await);
    };
    let scope = Scope::Workspaces {
        workspaces: vec![workspace],
    };
    let id = format!("cred_{}", uuid::Uuid::new_v4().simple());
    let prepared = ValueIn::Generate(body.spec).prepare(Kind::Secret, None, None)?;
    let sealed = prepared
        .seal(&state.gateway.keys, &id, Kind::Secret)
        .map_err(internal)?;
    let fingerprint = {
        let store = gateway_store(state);
        let key = cred::fingerprint_key(&store, &state.gateway.keys).map_err(internal)?;
        prepared.fingerprint(&key)
    };
    let at = crate::index::now_rfc3339();
    let row = Row {
        id,
        name: body.name,
        kind: Kind::Secret.as_str().into(),
        owner_user_id: entered.session.owner_user_id.clone(),
        description: body.description,
        env: None,
        scope_kind: scope.kind_str().into(),
        sealed,
        fingerprint,
        public_key: None,
        binding: Binding::None.to_json(),
        status: status::ACTIVE.into(),
        created_at: at.clone(),
        updated_at: at,
    };
    let auth_db = state.auth_db.lock().await;
    let taken = {
        let store = gateway_store(state);
        let taken = store
            .user_credential_by_name(&row.name)
            .map_err(internal)?
            .is_some();
        if !taken {
            store
                .insert_user_credential(&row, &scope)
                .map_err(internal)?;
            store
                .set_credential_creator(&row.id, session_id, &root, &host.id)
                .map_err(internal)?;
        }
        taken
    };
    if taken {
        drop(auth_db);
        return Err(refuse(
            state,
            host,
            session_id,
            name,
            StatusCode::CONFLICT,
            "name_taken",
        )
        .await);
    }
    let detail = serde_json::json!({"id": row.id, "name": row.name, "kind": row.kind,
                                    "fingerprint": row.fingerprint,
                                    "session": session_id, "host": host.id,
                                    "actor": "session"});
    let owner = Some(entered.session.owner_user_id.as_str());
    record(&auth_db, event::SET, owner, detail.clone());
    record(&auth_db, event::GENERATED, owner, detail);
    Ok(Generated {
        name: row.name,
        fingerprint: row.fingerprint,
    })
}
