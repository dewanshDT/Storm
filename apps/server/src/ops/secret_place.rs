//! Decision 165-5: `POST /v1/runtime/sessions/{id}/credentials/secret/{name}/place`.
//! The server writes a secret into an env file on a remote machine over an
//! in-scope ssh credential, so the value reaches neither the runtime host nor
//! the agent. The same scope and identity rules as a pull apply to the secret
//! and to the ssh credential; the destination host's key must be one the ssh
//! credential allows. Never a value in a response, event or log.

use axum::http::StatusCode;
use serde::Serialize;
use serde_json::{Map, Value};

use super::credentials::{detail, now, record as record_event};
use super::gateway_store;
use super::secret_host::{Entered, enter, internal, open, refuse, refuse_why, scope_of};
use crate::api::Shared;
use crate::auth::hosts::Host;
use crate::gateway::credentials::{self as cred, Binding, Kind, Row, event};
use crate::gateway::provider::Code;
use crate::gateway::ssh_place::{self, Outcome, PlaceError, Quote, Target};

pub const MAX_BODY: usize = 4 * 1024;

pub struct PlaceBody {
    target: Target,
    var: String,
    mode: Option<String>,
    with: Option<String>,
    quote: Quote,
}

impl PlaceBody {
    pub fn parse(bytes: &[u8]) -> Result<Self, Code> {
        let bad = |c: &'static str| Code::bad_request(c);
        let Ok(Value::Object(mut map)) = serde_json::from_slice::<Value>(bytes) else {
            return Err(bad("bad_request_body"));
        };
        if map
            .keys()
            .any(|k| !matches!(k.as_str(), "target" | "var" | "mode" | "with" | "quote"))
        {
            return Err(bad("bad_request_body"));
        }
        let text = |m: &mut Map<String, Value>, k: &str| match m.remove(k) {
            Some(Value::String(s)) => Some(s),
            _ => None,
        };
        let target = match map.remove("target") {
            Some(Value::Object(mut t)) => {
                let port = t.remove("port").and_then(|p| p.as_u64()).unwrap_or(22);
                let (user, host, path) = (
                    text(&mut t, "user"),
                    text(&mut t, "host"),
                    text(&mut t, "path"),
                );
                u16::try_from(port)
                    .ok()
                    .zip(user.zip(host).zip(path))
                    .and_then(|(port, ((user, host), path))| Target::new(&user, &host, port, &path))
                    .filter(|_| t.is_empty())
            }
            _ => None,
        };
        let target = target.ok_or_else(|| bad("bad_target"))?;
        let var = text(&mut map, "var")
            .filter(|v| ssh_place::valid_var(v))
            .ok_or_else(|| bad("bad_var"))?;
        let mode = match map.remove("mode") {
            None | Some(Value::Null) => None,
            Some(Value::String(m)) => {
                Some(ssh_place::normalise_mode(&m).ok_or_else(|| bad("bad_mode"))?)
            }
            _ => return Err(bad("bad_mode")),
        };
        let with = match map.remove("with") {
            None | Some(Value::Null) => None,
            Some(Value::String(w)) if cred::valid_name(&w) => Some(w),
            _ => return Err(bad("bad_name")),
        };
        let quote = match map.remove("quote") {
            None | Some(Value::Null) => Quote::None,
            Some(Value::String(q)) => Quote::parse(&q).ok_or_else(|| bad("bad_quote"))?,
            _ => return Err(bad("bad_quote")),
        };
        Ok(Self {
            target,
            var,
            mode,
            with,
            quote,
        })
    }
}

#[derive(Debug, Serialize)]
pub struct Placed {
    pub status: &'static str,
    pub created: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup_path: Option<String>,
    pub host: String,
    pub path: String,
    pub var: String,
}

struct Refuser<'a> {
    state: &'a Shared,
    host: &'a Host,
    session: &'a str,
    name: &'a str,
}

impl Refuser<'_> {
    async fn with(
        &self,
        status: StatusCode,
        code: &'static str,
        why: Option<&'static str>,
    ) -> Code {
        refuse_why(
            self.state,
            self.host,
            self.session,
            Some(self.name),
            status,
            code,
            why,
        )
        .await
    }

    async fn code(&self, status: StatusCode, code: &'static str) -> Code {
        refuse(
            self.state,
            self.host,
            self.session,
            Some(self.name),
            status,
            code,
        )
        .await
    }
}

/// The ssh credential that writes: the named one, else the first in scope
/// (by name) that lists the host. Each candidate is `(row, host key blobs)`.
async fn choose_ssh(
    state: &Shared,
    host: &Host,
    entered: &Entered,
    body: &PlaceBody,
    verified: bool,
    refuser: &Refuser<'_>,
) -> Result<(Row, Vec<Vec<u8>>), Code> {
    let mut rows = super::ssh_agent::in_scope_ssh(state, host, &entered.session.id)?;
    rows.sort_by(|a, b| a.name.cmp(&b.name));
    let allowed = |row: &Row| match row.binding() {
        Binding::Ssh(b) => {
            ssh_place::allowed_blobs(&b.allowed_hosts, &body.target.host, body.target.port)
        }
        _ => Vec::new(),
    };
    let chosen = match &body.with {
        Some(with) => {
            let Some(row) = rows.into_iter().find(|r| &r.name == with) else {
                return Err(refuser
                    .code(StatusCode::NOT_FOUND, "no_ssh_credential")
                    .await);
            };
            let blobs = allowed(&row);
            if blobs.is_empty() {
                return Err(refuser
                    .code(StatusCode::FORBIDDEN, "host_key_not_allowed")
                    .await);
            }
            (row, blobs)
        }
        None => {
            let found = rows
                .into_iter()
                .filter(|r| verified || r.scope_kind != "workspaces")
                .map(|r| {
                    let blobs = allowed(&r);
                    (r, blobs)
                })
                .find(|(_, blobs)| !blobs.is_empty());
            match found {
                Some(found) => found,
                None => {
                    return Err(refuser
                        .code(StatusCode::NOT_FOUND, "no_ssh_credential")
                        .await);
                }
            }
        }
    };
    if chosen.0.scope_kind == "workspaces" && !verified {
        return Err(refuser
            .code(StatusCode::FORBIDDEN, "identity_unverified")
            .await);
    }
    Ok(chosen)
}

/// `POST …/credentials/secret/{name}/place`.
pub async fn place(
    state: &Shared,
    host: &Host,
    session_id: &str,
    name: &str,
    body: &[u8],
    verified: bool,
) -> Result<Placed, Code> {
    let entered = enter(state, host, session_id, Some(name)).await?;
    let refuser = Refuser {
        state,
        host,
        session: session_id,
        name,
    };
    if !cred::valid_name(name) {
        return Err(refuser.code(StatusCode::NOT_FOUND, "not_in_scope").await);
    }
    let body = PlaceBody::parse(body)?;
    let (found, _) = scope_of(state, &entered, host)?;
    let Some(listed) = found.iter().find(|c| c.name == name) else {
        return Err(refuser.code(StatusCode::NOT_FOUND, "not_in_scope").await);
    };
    if listed.kind != Kind::Secret {
        return Err(refuser.code(StatusCode::CONFLICT, "wrong_kind").await);
    }
    let row = gateway_store(state)
        .user_credential_by_name(name)
        .map_err(internal)?;
    let Some(row) = row.filter(|r| r.kind() == Some(Kind::Secret)) else {
        return Err(refuser.code(StatusCode::NOT_FOUND, "not_in_scope").await);
    };
    if row.scope_kind == "workspaces" && !verified {
        return Err(refuser
            .code(StatusCode::FORBIDDEN, "identity_unverified")
            .await);
    }
    if !state.gateway.secret_guard.place_allowed(session_id) {
        return Err(refuser
            .code(StatusCode::TOO_MANY_REQUESTS, "rate_limited")
            .await);
    }
    let (ssh_row, allowed) = choose_ssh(state, host, &entered, &body, verified, &refuser).await?;
    let Some(value) = open(state, &row) else {
        let _ = gateway_store(state).mark_user_credential_needs_value(&row.id, &now());
        return Err(refuser.code(StatusCode::CONFLICT, "needs_value").await);
    };
    let rest = match ssh_place::quote(value.expose(), body.quote) {
        Ok(rest) => rest,
        Err(why) => {
            return Err(refuser
                .with(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "value_unquotable",
                    Some(why.text()),
                )
                .await);
        }
    };
    drop(value);
    let key = {
        let plain = state
            .gateway
            .keys
            .open(
                &ssh_row.id,
                &cred::seal_kind(&ssh_row.kind),
                &ssh_row.sealed,
            )
            .ok();
        plain
            .as_ref()
            .and_then(|p| std::str::from_utf8(p.expose()).ok())
            .and_then(|pem| russh::keys::decode_secret_key(pem, None).ok())
    };
    let Some(key) = key else {
        let _ = gateway_store(state).mark_user_credential_needs_value(&ssh_row.id, &now());
        return Err(refuser.code(StatusCode::CONFLICT, "needs_value").await);
    };
    let outcome = ssh_place::place(
        &body.target,
        allowed,
        key,
        &body.var,
        body.mode.as_deref(),
        &rest,
    )
    .await;
    drop(rest);
    let outcome = match outcome {
        Ok(o) => o,
        Err(e) => {
            let (status, code, why) = match e {
                PlaceError::HostKeyNotAllowed => {
                    (StatusCode::FORBIDDEN, "host_key_not_allowed", None)
                }
                PlaceError::ConnectFailed => (StatusCode::BAD_GATEWAY, "connect_failed", None),
                PlaceError::AuthFailed => (StatusCode::BAD_GATEWAY, "auth_failed", None),
                PlaceError::Remote(why) => (StatusCode::BAD_GATEWAY, "remote_failed", Some(why)),
            };
            return Err(refuser.with(status, code, why).await);
        }
    };
    let (status, created, backup_path) = match outcome {
        Outcome::Created => ("placed", true, None),
        Outcome::Unchanged => ("unchanged", false, None),
        Outcome::Replaced { backup } => ("placed", false, Some(backup)),
    };
    let mut d = detail(&row);
    d["session"] = session_id.into();
    d["host"] = host.id.clone().into();
    d["destination"] = body.target.destination().into();
    d["var"] = body.var.clone().into();
    d["via"] = ssh_row.name.clone().into();
    d["result"] = status.into();
    {
        let auth_db = state.auth_db.lock().await;
        record_event(
            &auth_db,
            event::PLACED,
            Some(&entered.session.owner_user_id),
            &now(),
            d,
        );
    }
    Ok(Placed {
        status,
        created,
        backup_path,
        host: body.target.host,
        path: body.target.path,
        var: body.var,
    })
}
