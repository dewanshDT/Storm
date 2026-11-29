//! Decision 165, slice 165-1: who may do what with the user's own
//! credentials. Owner only (the session tier; never an `stk_` key or a host
//! token), every change audited in `security_events` with ids, names, kinds
//! and fingerprints, never a value. Storage and validation are
//! `gateway::credentials`'s.

use axum::http::StatusCode;

use super::{gateway_store, pc_owner_only};
use crate::api::{ApiResult, Shared};
use crate::auth::authz::Actor;
use crate::gateway::credentials::{
    self as cred, AgentCredential, AgentCredentials, AgentSet, Binding, CreateBody, Kind,
    PatchBody, Row, Scope, SetBody, SetMember, SetRow, SetView, ValueBody, View, event, status,
};
use crate::gateway::provider::Code;

fn internal(e: impl std::fmt::Display) -> Code {
    Code::internal_in("credentials", e)
}

#[derive(Debug, serde::Serialize)]
pub struct Listing {
    pub credentials: Vec<View>,
    pub sets: Vec<SetView>,
}

pub(super) fn now() -> String {
    crate::index::now_rfc3339()
}

pub(super) fn record(
    auth_db: &crate::auth::AuthDb,
    event: &str,
    user: Option<&str>,
    at: &str,
    detail: serde_json::Value,
) {
    if let Err(e) = auth_db.record_event(event, user, None, at, &detail.to_string()) {
        tracing::warn!(error = %e, event, "could not record a credential security event");
    }
}

pub(super) fn detail(row: &Row) -> serde_json::Value {
    serde_json::json!({"id": row.id, "name": row.name, "kind": row.kind,
                       "fingerprint": row.fingerprint})
}

fn view_in(
    store: &crate::gateway::store::GatewayDb,
    keys: &crate::gateway::crypto::Keyring,
    row: &Row,
) -> Result<View, Code> {
    let scope = store.user_credential_scope(row).map_err(internal)?;
    let sets = store.sets_containing(&row.id).map_err(internal)?;
    let mut view = View::of(row, scope, sets, keys);
    view.created_by = store.credential_creator(&row.id).map_err(internal)?;
    Ok(view)
}

fn view_of(state: &Shared, row: &Row) -> Result<View, Code> {
    view_in(&gateway_store(state), &state.gateway.keys, row)
}

fn set_view(store: &crate::gateway::store::GatewayDb, set: SetRow) -> Result<SetView, Code> {
    let names = store.credential_names().map_err(internal)?;
    Ok(SetView {
        name: set.name,
        members: set
            .members
            .into_iter()
            .filter_map(|id| {
                let name = names.get(&id)?.clone();
                Some(SetMember { id, name })
            })
            .collect(),
        updated_at: set.updated_at,
    })
}

fn check_hosts(auth_db: &crate::auth::AuthDb, scope: &Scope) -> Result<(), Code> {
    if let Scope::Hosts { hosts } = scope {
        for host in hosts {
            match auth_db.host_by_id(host).map_err(internal)? {
                Some(h) if !h.is_revoked() => {}
                _ => return Err(cred::unprocessable("unknown_host")),
            }
        }
    }
    Ok(())
}

pub async fn list(state: &Shared, actor: &Actor) -> Result<Listing, Code> {
    pc_owner_only(actor)?;
    let store = gateway_store(state);
    let mut credentials = Vec::new();
    for row in store.user_credentials().map_err(internal)? {
        credentials.push(view_in(&store, &state.gateway.keys, &row)?);
    }
    let mut sets = Vec::new();
    for set in store.credential_sets().map_err(internal)? {
        sets.push(set_view(&store, set)?);
    }
    Ok(Listing { credentials, sets })
}

pub async fn create(state: &Shared, actor: &Actor, body: CreateBody) -> Result<View, Code> {
    pc_owner_only(actor)?;
    let auth_db = state.auth_db.lock().await;
    check_hosts(&auth_db, &body.scope)?;
    let id = format!("cred_{}", uuid::Uuid::new_v4().simple());
    let prepared =
        body.value
            .prepare(body.kind, body.binding.attach(), body.passphrase.as_ref())?;
    let sealed = prepared
        .seal(&state.gateway.keys, &id, body.kind)
        .map_err(internal)?;
    let fingerprint = prepared.fingerprint(&fingerprint_key(state)?);
    let at = now();
    let row = Row {
        id,
        name: body.name,
        kind: body.kind.as_str().into(),
        owner_user_id: actor.user_id().to_string(),
        description: body.description,
        env: body.env,
        scope_kind: body.scope.kind_str().into(),
        sealed,
        fingerprint,
        public_key: prepared.public_key.clone(),
        binding: body.binding.to_json(),
        status: status::ACTIVE.into(),
        created_at: at.clone(),
        updated_at: at.clone(),
    };
    {
        let store = gateway_store(state);
        if store
            .user_credential_by_name(&row.name)
            .map_err(internal)?
            .is_some()
        {
            return Err(cred::name_taken());
        }
        store
            .insert_user_credential(&row, &body.scope)
            .map_err(internal)?;
    }
    record(
        &auth_db,
        event::SET,
        Some(actor.user_id()),
        &at,
        detail(&row),
    );
    if prepared.generated {
        record(
            &auth_db,
            event::GENERATED,
            Some(actor.user_id()),
            &at,
            detail(&row),
        );
    }
    drop(auth_db);
    view_of(state, &row)
}

fn fingerprint_key(state: &Shared) -> Result<cred::FingerprintKey, Code> {
    cred::fingerprint_key(&gateway_store(state), &state.gateway.keys).map_err(internal)
}

fn own_row(state: &Shared, id: &str) -> Result<Row, Code> {
    gateway_store(state)
        .user_credential(id)
        .map_err(internal)?
        .ok_or_else(cred::not_found)
}

pub async fn replace_value(
    state: &Shared,
    actor: &Actor,
    id: &str,
    body: ValueBody,
) -> Result<View, Code> {
    pc_owner_only(actor)?;
    let auth_db = state.auth_db.lock().await;
    let mut row = own_row(state, id)?;
    let kind = row.kind().ok_or_else(|| internal("unknown stored kind"))?;
    let binding = row.binding();
    let prepared = body
        .value
        .prepare(kind, binding.attach(), body.passphrase.as_ref())?;
    row.sealed = prepared
        .seal(&state.gateway.keys, &row.id, kind)
        .map_err(internal)?;
    row.fingerprint = prepared.fingerprint(&fingerprint_key(state)?);
    row.public_key = prepared.public_key.clone();
    row.status = status::ACTIVE.into();
    row.updated_at = now();
    gateway_store(state)
        .update_user_credential(&row, None)
        .map_err(internal)?;
    record(
        &auth_db,
        event::REPLACED,
        Some(actor.user_id()),
        &row.updated_at,
        detail(&row),
    );
    if prepared.generated {
        record(
            &auth_db,
            event::GENERATED,
            Some(actor.user_id()),
            &row.updated_at,
            detail(&row),
        );
    }
    drop(auth_db);
    view_of(state, &row)
}

pub async fn patch(state: &Shared, actor: &Actor, id: &str, body: PatchBody) -> Result<View, Code> {
    pc_owner_only(actor)?;
    let auth_db = state.auth_db.lock().await;
    let mut row = own_row(state, id)?;
    let kind = row.kind().ok_or_else(|| internal("unknown stored kind"))?;
    let mut changed = Vec::new();
    if let Some(name) = body.name
        && name != row.name
    {
        let taken = gateway_store(state)
            .user_credential_by_name(&name)
            .map_err(internal)?;
        if taken.is_some() {
            return Err(cred::name_taken());
        }
        row.name = name;
        changed.push("name");
    }
    if let Some(d) = body.description
        && d != row.description
    {
        row.description = d;
        changed.push("description");
    }
    if let Some(env) = body.env
        && env != row.env
    {
        row.env = env;
        changed.push("env");
    }
    let mismatch = || Code::bad_request("bad_binding");
    match (kind, body.ssh, body.http) {
        (_, None, None) => {}
        (Kind::Ssh, Some(b), None) => {
            row.binding = Binding::Ssh(b).to_json();
            changed.push("ssh");
        }
        (Kind::Http, None, Some(b)) => {
            let was_basic = row.binding().attach().map(|a| a.kind) == Some(cred::AttachKind::Basic);
            if was_basic != (b.attach.kind == cred::AttachKind::Basic) {
                return Err(mismatch().with_message(
                    "a basic credential holds a username and password: delete it and add it again to change that",
                ));
            }
            row.binding = Binding::Http(b).to_json();
            changed.push("http");
        }
        _ => return Err(mismatch()),
    }
    let scope = match body.scope {
        Some(s) => {
            check_hosts(&auth_db, &s)?;
            row.scope_kind = s.kind_str().into();
            changed.push("scope");
            Some(s)
        }
        None => None,
    };
    if changed.is_empty() {
        drop(auth_db);
        return view_of(state, &row);
    }
    row.updated_at = now();
    gateway_store(state)
        .update_user_credential(&row, scope.as_ref())
        .map_err(internal)?;
    let mut d = detail(&row);
    d["changed"] = serde_json::json!(changed);
    record(
        &auth_db,
        event::CHANGED,
        Some(actor.user_id()),
        &row.updated_at,
        d,
    );
    drop(auth_db);
    view_of(state, &row)
}

pub async fn delete(state: &Shared, actor: &Actor, id: &str) -> Result<(), Code> {
    pc_owner_only(actor)?;
    let auth_db = state.auth_db.lock().await;
    let row = own_row(state, id)?;
    let sets = gateway_store(state)
        .delete_user_credential(id)
        .map_err(internal)?
        .unwrap_or_default();
    let at = now();
    record(
        &auth_db,
        event::REMOVED,
        Some(actor.user_id()),
        &at,
        detail(&row),
    );
    for set in sets {
        record(
            &auth_db,
            event::SET_CHANGED,
            Some(actor.user_id()),
            &at,
            serde_json::json!({"set": set, "removed": row.name, "reason": "credential_removed"}),
        );
    }
    Ok(())
}

pub async fn put_set(
    state: &Shared,
    actor: &Actor,
    name: &str,
    body: SetBody,
) -> Result<SetView, Code> {
    pc_owner_only(actor)?;
    if !cred::valid_set_name(name) {
        return Err(Code::bad_request("bad_name"));
    }
    let auth_db = state.auth_db.lock().await;
    let at = now();
    let view = {
        let store = gateway_store(state);
        if body.members.is_empty() && store.credential_set(name).map_err(internal)?.is_none() {
            return Err(cred::not_found());
        }
        for id in &body.members {
            let row = store
                .user_credential(id)
                .map_err(internal)?
                .ok_or_else(cred::not_found)?;
            if row.kind() != Some(Kind::Secret) {
                return Err(cred::unprocessable("not_secret_kind"));
            }
        }
        let exists = store
            .put_credential_set(name, &body.members, &at)
            .map_err(internal)?;
        let set = if exists {
            store.credential_set(name).map_err(internal)?
        } else {
            None
        };
        set_view(
            &store,
            set.unwrap_or(SetRow {
                name: name.to_string(),
                members: Vec::new(),
                updated_at: at.clone(),
            }),
        )?
    };
    record(
        &auth_db,
        event::SET_CHANGED,
        Some(actor.user_id()),
        &at,
        serde_json::json!({"set": name,
            "members": view.members.iter().map(|m| m.name.clone()).collect::<Vec<_>>()}),
    );
    Ok(view)
}

pub async fn delete_set(state: &Shared, actor: &Actor, name: &str) -> Result<(), Code> {
    pc_owner_only(actor)?;
    let auth_db = state.auth_db.lock().await;
    let gone = gateway_store(state)
        .delete_credential_set(name)
        .map_err(internal)?;
    if !gone {
        return Err(cred::not_found());
    }
    record(
        &auth_db,
        event::SET_CHANGED,
        Some(actor.user_id()),
        &now(),
        serde_json::json!({"set": name, "members": [], "reason": "set_deleted"}),
    );
    Ok(())
}

/// A revoked host leaves every `hosts` scope.
pub(super) async fn forget_host(state: &Shared, host_id: &str) {
    let removed = gateway_store(state).remove_user_credential_host(host_id);
    let Ok(removed) = removed else {
        tracing::warn!(
            host_id,
            "credentials: could not drop a revoked host from the scopes"
        );
        return;
    };
    if removed.is_empty() {
        return;
    }
    let at = now();
    let auth_db = state.auth_db.lock().await;
    for row in removed {
        let mut d = detail(&row);
        d["removed_host"] = serde_json::json!(host_id);
        d["reason"] = serde_json::json!("host_revoked");
        record(&auth_db, event::CHANGED, None, &at, d);
    }
}

/// At boot, from `reconcile_single_user`: audits what `Gateway::open` found
/// unreadable, and drops credentials some other account left (decision 82).
pub(crate) async fn reconcile(state: &Shared) -> anyhow::Result<()> {
    let unreadable = std::mem::take(&mut *state.gateway.credentials_unreadable.lock().unwrap());
    let at = now();
    let auth_db = state.auth_db.lock().await;
    for u in unreadable {
        record(
            &auth_db,
            event::UNREADABLE,
            None,
            &at,
            serde_json::json!({"id": u.id, "name": u.name, "kind": u.kind,
                               "fingerprint": u.fingerprint, "reason": "data_key_missing"}),
        );
    }
    let Some(account) = auth_db.account()? else {
        return Ok(());
    };
    let orphans: Vec<Row> = {
        let store = gateway_store(state);
        let mut gone = Vec::new();
        for row in store.user_credentials()? {
            if row.owner_user_id != account.id {
                store.delete_user_credential(&row.id)?;
                gone.push(row);
            }
        }
        gone
    };
    for row in orphans {
        let mut d = detail(&row);
        d["former_owner"] = serde_json::json!(row.owner_user_id);
        d["reason"] = serde_json::json!("single_user");
        record(&auth_db, event::REMOVED, Some(&account.id), &at, d);
    }
    Ok(())
}

/// The session's working directory as the server knows it: the `cwd` its
/// launch recorded (a child's), else its workspace's canonical path as the
/// host reported it. `None` when neither is known, which leaves every
/// workspace-scoped credential out.
pub(super) fn session_cwd(
    state: &Shared,
    session_id: &str,
    caps: Option<&crate::agent::Capabilities>,
) -> Option<String> {
    if let Ok(Some(launch)) = state.agent.launch_of(session_id)
        && let Some(cwd) = launch.cwd
    {
        return Some(cwd);
    }
    let record = state.agent.get(session_id).ok()?;
    caps?.workspace_paths.get(&record.workspace).cloned()
}

/// What a session may use: its own working directory and its root
/// ancestor's both bound workspace scopes, so a child started with a `cwd`
/// in another workspace gains nothing its parent lacks. An unknown cwd (or
/// an unreadable lineage) leaves workspace scopes out. **Every host-side
/// check goes through here**, never `credentials_in_scope` directly.
pub(crate) fn session_in_scope(
    state: &Shared,
    session_id: &str,
    host_id: &str,
    caps: Option<&crate::agent::Capabilities>,
) -> anyhow::Result<(Vec<cred::InScope>, Vec<cred::SetInScope>)> {
    let mut cwds = vec![session_cwd(state, session_id, caps)];
    match state.agent.root_session(session_id) {
        Ok(root) if root != session_id => cwds.push(session_cwd(state, &root, caps)),
        Ok(_) => {}
        Err(_) => cwds.push(None),
    }
    let cwds: Vec<Option<&str>> = cwds.iter().map(Option::as_deref).collect();
    let store = gateway_store(state);
    let found = cred::credentials_in_scope(&store, host_id, &cwds)?;
    let sets = cred::sets_in_scope(&store, &found)?;
    Ok((found, sets))
}

/// The `list_credentials` tool: what is in scope for the calling session.
pub async fn list_for_agent(state: &Shared, actor: &Actor) -> ApiResult<AgentCredentials> {
    let Actor::Agent {
        session_id,
        host_id,
        ..
    } = actor
    else {
        return Err(crate::api::ApiError(
            StatusCode::BAD_REQUEST,
            "only an agent session has credentials in scope".into(),
        ));
    };
    let caps = state.agent.host_live(host_id).capabilities;
    let has = |kind: Kind| {
        caps.as_ref()
            .is_some_and(|c| c.credentials.iter().any(|k| k == kind.as_str()))
    };
    let (found, sets) =
        session_in_scope(state, session_id, host_id, caps.as_ref()).map_err(super::internal)?;
    let store = gateway_store(state);
    let http_of = |name: &str| match store.user_credential_by_name(name) {
        Ok(Some(row)) => match row.binding() {
            Binding::Http(b) => Some(b),
            _ => None,
        },
        _ => None,
    };
    Ok(AgentCredentials {
        credentials: found
            .into_iter()
            .map(|c| AgentCredential {
                usage: match (c.kind, has(c.kind).then(|| http_of(&c.name)).flatten()) {
                    (Kind::Http, Some(b)) => {
                        let first = b.base_urls.first().cloned().unwrap_or_default();
                        let mut text = format!(
                            "$STORM_CRED_{} is a base URL for {first}; send requests to it and Storm adds the credential. \
                             What the upstream returns (a Set-Cookie, a token it issues) reaches you and is as good as the credential",
                            c.name
                        );
                        if b.substitution {
                            text.push_str(&format!(
                                ". {{{{cred:{}}}}} in a header or body sent to its base URL is replaced with the credential (allowed only there): anything you write that the destination shows back, you can read",
                                c.name
                            ));
                        }
                        text
                    }
                    _ => cred::use_hint(c.kind, &c.name, has(c.kind)),
                },
                kind: c.kind.as_str(),
                readable_by_agents: c.kind == Kind::Secret,
                name: c.name,
                description: c.description,
                env: c.env,
            })
            .collect(),
        sets: sets
            .into_iter()
            .map(|s| AgentSet {
                usage: cred::set_use_hint(&s.name, has(Kind::Secret)),
                name: s.name,
                members: s.members,
            })
            .collect(),
    })
}
