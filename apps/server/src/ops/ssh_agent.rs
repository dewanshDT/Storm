//! Decision 165-3: the host tier of an agent's ssh keys. A host's per-session
//! ssh-agent asks for the public keys in scope and for signatures; the server
//! signs, after `gateway::ssh_sign` has checked the connection, and the key
//! never leaves it. Every refusal is a `credential_refused` row (at most one
//! a minute for the same reason), and a first login to a host key a
//! `credential_used` row. Never a key, a signature or the data signed.

use axum::http::StatusCode;
use serde::{Deserialize, Serialize};

use super::credentials::{detail, now, record, session_in_scope};
use super::gateway_store;
use crate::api::Shared;
use crate::auth::hosts::Host;
use crate::gateway::credentials::{self as cred, Binding, Kind, Row, event, status};
use crate::gateway::provider::Code;
use crate::gateway::ssh_sign::{self, Bind, Refusal, SignError};

const MAX_BODY_BYTES: usize = 64 * 1024;
pub const BODY_LIMIT: usize = MAX_BODY_BYTES;

/// Tells the agent manager how to find out whether a session has an ssh
/// credential in scope, for the `start` it sends: the rule signing applies.
pub fn wire_scope(state: &Shared) {
    let weak = std::sync::Arc::downgrade(state);
    state
        .agent
        .set_ssh_scope(std::sync::Arc::new(move |session, host| {
            let Some(state) = weak.upgrade() else {
                return false;
            };
            let caps = state.agent.host_live(host).capabilities;
            session_in_scope(&state, session, host, caps.as_ref())
                .is_ok_and(|(found, _)| found.iter().any(|c| c.kind == Kind::Ssh))
        }));
}

#[derive(Debug, Serialize)]
pub struct KeyView {
    pub name: String,
    pub public_key: String,
}

#[derive(Debug, Serialize)]
pub struct Keys {
    pub keys: Vec<KeyView>,
}

#[derive(Debug, Serialize)]
pub struct Signed {
    pub signature: String,
}

#[derive(Deserialize)]
struct RawBind {
    hostkey: String,
    session_id: String,
    signature: String,
    #[serde(default)]
    is_forwarding: bool,
}

#[derive(Deserialize)]
struct RawSign {
    key: String,
    data: String,
    #[serde(default)]
    flags: u32,
    #[serde(default)]
    binds: Vec<RawBind>,
}

pub struct SignBody {
    key: String,
    data: Vec<u8>,
    flags: u32,
    binds: Vec<Bind>,
}

impl SignBody {
    pub fn parse(bytes: &[u8]) -> Result<Self, Code> {
        let bad = || Code::bad_request("bad_request_body");
        let raw: RawSign = serde_json::from_slice(bytes).map_err(|_| bad())?;
        let b64 = |s: &str| {
            data_encoding::BASE64
                .decode(s.as_bytes())
                .map_err(|_| bad())
        };
        if raw.binds.len() > ssh_sign::MAX_BINDS || raw.key.len() > 64 {
            return Err(bad());
        }
        let data = b64(&raw.data)?;
        if data.len() > ssh_sign::MAX_DATA_BYTES {
            return Err(bad());
        }
        let binds = raw
            .binds
            .iter()
            .map(|b| {
                Ok(Bind {
                    hostkey: b64(&b.hostkey)?,
                    session_id: b64(&b.session_id)?,
                    signature: b64(&b.signature)?,
                    is_forwarding: b.is_forwarding,
                })
            })
            .collect::<Result<_, Code>>()?;
        Ok(Self {
            key: raw.key,
            data,
            flags: raw.flags,
            binds,
        })
    }
}

/// The session, which must be on this host.
fn own_session(
    state: &Shared,
    host: &Host,
    session_id: &str,
) -> Result<crate::agent::store::SessionRecord, Code> {
    match state.agent.get(session_id) {
        Ok(r) if r.host_id == host.id => Ok(r),
        _ => Err(cred::not_found()),
    }
}

/// The active ssh credentials in scope for the session, by the one scope
/// check every host-side feature shares.
pub(super) fn in_scope_ssh(
    state: &Shared,
    host: &Host,
    session_id: &str,
) -> Result<Vec<Row>, Code> {
    let caps = state.agent.host_live(&host.id).capabilities;
    let (found, _) =
        session_in_scope(state, session_id, &host.id, caps.as_ref()).map_err(Code::internal)?;
    let store = gateway_store(state);
    Ok(store
        .user_credentials()
        .map_err(Code::internal)?
        .into_iter()
        .filter(|row| {
            row.kind() == Some(Kind::Ssh)
                && row.effective_status(&state.gateway.keys) == status::ACTIVE
                && found
                    .iter()
                    .any(|c| c.kind == Kind::Ssh && c.name == row.name)
        })
        .collect())
}

/// `GET /v1/runtime/sessions/{id}/credentials/ssh/keys`: the public halves
/// the session's agent offers.
pub async fn keys(
    state: &Shared,
    host: &Host,
    session_id: &str,
    verified: bool,
) -> Result<Keys, Code> {
    let record = own_session(state, host, session_id)?;
    if record.status != "running" {
        return Err(Code::new(StatusCode::CONFLICT, "not_running"));
    }
    let keys = in_scope_ssh(state, host, session_id)?
        .into_iter()
        // A host that cannot prove who connects is not offered a key it
        // would be refused a signature for.
        .filter(|row| verified || row.scope_kind != "workspaces")
        .filter_map(|row| {
            Some(KeyView {
                public_key: row.public_key?,
                name: row.name,
            })
        })
        .collect();
    Ok(Keys { keys })
}

struct Ctx<'a> {
    state: &'a Shared,
    host: &'a Host,
    session: &'a str,
    owner: &'a str,
}

impl Ctx<'_> {
    async fn refuse(
        &self,
        row: Option<&Row>,
        name: &str,
        reason: &'static str,
        status: StatusCode,
    ) -> Code {
        let id = row.map_or("", |r| r.id.as_str());
        let first = self
            .state
            .gateway
            .ssh_ledger
            .lock()
            .unwrap()
            .refusal_is_new(self.session, id, reason);
        if first {
            let mut d = match row {
                Some(r) => detail(r),
                None => serde_json::json!({"name": name, "kind": "ssh"}),
            };
            d["session"] = self.session.into();
            d["host"] = self.host.id.clone().into();
            d["reason"] = reason.into();
            let auth_db = self.state.auth_db.lock().await;
            record(&auth_db, event::REFUSED, Some(self.owner), &now(), d);
        }
        Code::new(status, reason)
    }

    async fn refused(&self, row: &Row, why: Refusal, status: StatusCode) -> Code {
        self.refuse(Some(row), &row.name, why.code(), status).await
    }
}

/// `POST /v1/runtime/sessions/{id}/credentials/ssh/sign`.
pub async fn sign(
    state: &Shared,
    host: &Host,
    session_id: &str,
    body: SignBody,
    verified: bool,
) -> Result<Signed, Code> {
    let session = own_session(state, host, session_id)?;
    let ctx = Ctx {
        state,
        host,
        session: session_id,
        owner: &session.owner_user_id,
    };
    if session.status != "running" {
        return Err(ctx
            .refuse(None, &body.key, "not_running", StatusCode::CONFLICT)
            .await);
    }
    let named = gateway_store(state)
        .user_credential_by_name(&body.key)
        .map_err(Code::internal)?;
    let Some(row) = named.filter(|r| r.kind() == Some(Kind::Ssh)) else {
        return Err(ctx
            .refuse(None, &body.key, "out_of_scope", StatusCode::NOT_FOUND)
            .await);
    };
    let usable = in_scope_ssh(state, host, session_id)?
        .iter()
        .any(|r| r.id == row.id);
    if !usable {
        return Err(ctx
            .refuse(Some(&row), &row.name, "out_of_scope", StatusCode::NOT_FOUND)
            .await);
    }
    if !verified && row.scope_kind == "workspaces" {
        return Err(ctx
            .refuse(
                Some(&row),
                &row.name,
                "identity_unverified",
                StatusCode::FORBIDDEN,
            )
            .await);
    }
    let (Some(public), Binding::Ssh(binding)) = (row.public_key.as_deref(), row.binding()) else {
        return Err(Code::internal("an ssh credential without its public key"));
    };
    let blob = public
        .split_whitespace()
        .nth(1)
        .and_then(|b| data_encoding::BASE64.decode(b.as_bytes()).ok())
        .ok_or_else(|| Code::internal("an ssh credential with an unreadable public key"))?;
    let checked = match ssh_sign::check(&body.binds, &binding.allowed_hosts, &blob, &body.data) {
        Ok(c) => c,
        Err(why) => return Err(ctx.refused(&row, why, StatusCode::FORBIDDEN).await),
    };
    let plain = state
        .gateway
        .keys
        .open(&row.id, &cred::seal_kind(&row.kind), &row.sealed)
        .ok();
    let Some(pem) = plain
        .as_ref()
        .and_then(|p| std::str::from_utf8(p.expose()).ok())
    else {
        let _ = gateway_store(state).mark_user_credential_needs_value(&row.id, &now());
        return Err(ctx
            .refuse(Some(&row), &row.name, "unreadable", StatusCode::NOT_FOUND)
            .await);
    };
    let allowed = state
        .gateway
        .ssh_ledger
        .lock()
        .unwrap()
        .sign_allowed(session_id, &row.id);
    if !allowed {
        return Err(ctx
            .refused(&row, Refusal::RateLimited, StatusCode::TOO_MANY_REQUESTS)
            .await);
    }
    let signature = match ssh_sign::sign(pem, body.flags, &body.data) {
        Ok(s) => s,
        Err(SignError::Refused(why)) => {
            return Err(ctx.refused(&row, why, StatusCode::FORBIDDEN).await);
        }
        Err(SignError::Unusable) => {
            return Err(ctx
                .refuse(Some(&row), &row.name, "unusable", StatusCode::NOT_FOUND)
                .await);
        }
    };
    let first = state.gateway.ssh_ledger.lock().unwrap().use_is_new(
        session_id,
        &row.id,
        &checked.destination,
    );
    if first {
        let mut d = detail(&row);
        d["session"] = session_id.into();
        d["host"] = host.id.clone().into();
        d["destination"] = checked.destination.into();
        let auth_db = state.auth_db.lock().await;
        record(
            &auth_db,
            event::USED,
            Some(&session.owner_user_id),
            &now(),
            d,
        );
    }
    Ok(Signed {
        signature: data_encoding::BASE64.encode(&signature),
    })
}
