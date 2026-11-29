// Decision 165-4's host-tier routes: the pull of kind `secret` and the
// session-made `generate`. Included by `api.rs`'s test module for its helpers.

use super::*;
use crate::ops::secret_host::{GENERATE_PER_ROOT, REFUSALS_PER_WINDOW};
use axum::http::StatusCode;

const SECRET: &str = "secret";

fn pull_path(session: &str, name: &str) -> String {
    format!("/v1/runtime/sessions/{session}/credentials/secret/{name}")
}

fn set_path(session: &str, set: &str) -> String {
    format!("/v1/runtime/sessions/{session}/credential-sets/{set}")
}

fn gen_path(session: &str) -> String {
    format!("/v1/runtime/sessions/{session}/credentials/secret")
}

pub(super) async fn make(f: &SyncFixture, name: &str, scope: serde_json::Value) -> String {
    let (status, body) = cred_create(&f.app, &f.owner_bearer, cred_secret(name, scope)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["id"].as_str().unwrap().to_string()
}

pub(super) async fn running_fixture(dir: &FsPath) -> (SyncFixture, String) {
    running_fixture_in(dir, serde_json::json!({"storm": "/w/a"})).await
}

async fn running_fixture_in(dir: &FsPath, paths: serde_json::Value) -> (SyncFixture, String) {
    let mut f = sync_fixture(dir, false).await;
    let mut caps = sync_caps(false);
    caps["workspace_paths"] = paths;
    caps["credentials"] = serde_json::json!([SECRET]);
    f.state
        .agent
        .hello(&f.host, serde_json::from_value(caps).unwrap())
        .unwrap();
    let _ = &mut f.link;
    let session = f.launch("claude-code").await["id"]
        .as_str()
        .unwrap()
        .to_string();
    f.report(&session, "running").await;
    (f, session)
}

async fn host_get(f: &SyncFixture, path: &str) -> (StatusCode, axum::http::HeaderMap, String) {
    host_get_as(f, path, "verified").await
}

async fn host_get_as(
    f: &SyncFixture,
    path: &str,
    identity: &str,
) -> (StatusCode, axum::http::HeaderMap, String) {
    let mut request = get_with_auth(path, &f.host_bearer);
    request
        .headers_mut()
        .insert("x-storm-identity", identity.parse().unwrap());
    let response = f.app.clone().oneshot(request).await.unwrap();
    let (status, headers) = (response.status(), response.headers().clone());
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, headers, String::from_utf8(bytes.to_vec()).unwrap())
}

fn verified_post(
    f: &SyncFixture,
    session: &str,
    body: serde_json::Value,
) -> axum::http::Request<axum::body::Body> {
    let mut req = post_json_with_auth(&gen_path(session), body, &f.host_bearer);
    req.headers_mut()
        .insert("x-storm-identity", "verified".parse().unwrap());
    req
}

pub(super) async fn refusals(state: &Shared) -> Vec<String> {
    security_events(state)
        .await
        .into_iter()
        .filter(|(k, _)| k == "credential_refused")
        .map(|(_, d)| d)
        .collect()
}

#[tokio::test]
async fn a_running_session_pulls_what_is_in_scope_and_nothing_else() {
    let dir = tempdir::TempDir::new("storm-secret-pull").unwrap();
    let (f, session) = running_fixture(dir.path()).await;
    let global = serde_json::json!({"kind": "global"});
    let ws = |p: &str| serde_json::json!({"kind": "workspaces", "workspaces": [p]});
    let one = make(&f, "GLOBAL_ONE", global.clone()).await;
    let in_a = make(&f, "IN_A", ws("/w/a")).await;
    let in_b = make(&f, "IN_B", ws("/w/b")).await;
    cred_create(
        &f.app,
        &f.owner_bearer,
        serde_json::json!({"name": "GH_KEY", "kind": "ssh", "scope": global, "value": SSH_KEY,
            "ssh": {"allowed_hosts": [format!("github.com {}", SSH_PUB.trim())]}}),
    )
    .await;
    for (name, members) in [("pair", [&one, &in_a]), ("mixed", [&one, &in_b])] {
        let (status, _) = send(
            &f.app,
            put_json_with_auth(
                &format!("/v1/credential-sets/{name}"),
                serde_json::json!({"members": members}),
                &f.owner_bearer,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    let (status, headers, body) = host_get(&f, &pull_path(&session, "GLOBAL_ONE")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(headers["cache-control"], "no-store");
    let pulled: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(pulled["value"], CRED_CANARY);
    assert_eq!(pulled["name"], "GLOBAL_ONE");
    let (status, _, _) = host_get(&f, &pull_path(&session, "GLOBAL_ONE")).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = host_get(&f, &pull_path(&session, "IN_A")).await;
    assert_eq!(status, StatusCode::OK);

    for (name, status, code) in [
        ("IN_B", StatusCode::NOT_FOUND, "not_in_scope"),
        ("NO_SUCH", StatusCode::NOT_FOUND, "not_in_scope"),
        ("lower", StatusCode::NOT_FOUND, "not_in_scope"),
        ("GH_KEY", StatusCode::CONFLICT, "wrong_kind"),
    ] {
        let (got, _, body) = host_get(&f, &pull_path(&session, name)).await;
        assert_eq!((got, body.contains(code)), (status, true), "{name} {body}");
        assert!(!body.contains(CRED_CANARY));
    }

    let (status, _, body) = host_get(&f, &set_path(&session, "pair")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let set: serde_json::Value = serde_json::from_str(&body).unwrap();
    let names: Vec<_> = set["members"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["GLOBAL_ONE", "IN_A"]);
    let (status, _, body) = host_get(&f, &set_path(&session, "mixed")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body.contains("set_partly_out_of_scope"), "{body}");
    assert!(!body.contains(CRED_CANARY));
    let (status, _, _) = host_get(&f, &set_path(&session, "nope")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let events = security_events(&f.state).await;
    let used: Vec<_> = events
        .iter()
        .filter(|(k, _)| k == "credential_used")
        .collect();
    let global_used = used.iter().filter(|(_, d)| d.contains("GLOBAL_ONE")).count();
    assert_eq!(global_used, 1, "once per session and credential: {used:?}");
    assert!(used.iter().all(|(_, d)| d.contains(&session)));
    let refused = refusals(&f.state).await;
    for reason in ["not_in_scope", "wrong_kind"] {
        assert!(refused.iter().any(|d| d.contains(reason)), "{reason}");
    }
    for (kind, detail) in &events {
        assert_no_canary(kind, detail);
    }
}

#[tokio::test]
async fn a_session_that_is_not_running_or_not_the_hosts_pulls_nothing() {
    let dir = tempdir::TempDir::new("storm-secret-state").unwrap();
    let (f, session) = running_fixture(dir.path()).await;
    make(&f, "GLOBAL_ONE", serde_json::json!({"kind": "global"})).await;

    let starting = f.launch("claude-code").await["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (status, _, body) = host_get(&f, &pull_path(&starting, "GLOBAL_ONE")).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(body.contains("session_not_running"), "{body}");

    let (other_host, other_token) = enroll_a_host(&f.app, &f.owner_bearer).await;
    assert_ne!(other_host, f.host);
    let response = f
        .app
        .clone()
        .oneshot(get_with_auth(
            &pull_path(&session, "GLOBAL_ONE"),
            &format!("Bearer {other_token}"),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let (status, _, _) = host_get(&f, &pull_path("ags_nope", "GLOBAL_ONE")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    f.report(&session, "completed").await;
    let (status, _, _) = host_get(&f, &pull_path(&session, "GLOBAL_ONE")).await;
    assert_eq!(status, StatusCode::CONFLICT);

    let owner_try = f
        .app
        .clone()
        .oneshot(get_with_auth(&pull_path(&session, "GLOBAL_ONE"), &f.owner_bearer))
        .await
        .unwrap();
    assert!(!owner_try.status().is_success(), "the session tier has no such route");
}

#[tokio::test]
async fn a_refusal_flood_is_audited_only_up_to_a_cap() {
    let dir = tempdir::TempDir::new("storm-secret-flood").unwrap();
    let (f, session) = running_fixture(dir.path()).await;
    for _ in 0..(REFUSALS_PER_WINDOW + 15) {
        let (status, _, _) = host_get(&f, &pull_path(&session, "NO_SUCH")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
    assert_eq!(refusals(&f.state).await.len(), REFUSALS_PER_WINDOW as usize);
}

#[tokio::test]
async fn generate_makes_a_workspace_scoped_secret_and_refuses_a_taken_name() {
    let dir = tempdir::TempDir::new("storm-secret-generate").unwrap();
    let (f, session) = running_fixture(dir.path()).await;
    let post = |body: serde_json::Value| {
        let app = f.app.clone();
        let mut req = post_json_with_auth(&gen_path(&session), body, &f.host_bearer);
        req.headers_mut()
            .insert("x-storm-identity", "verified".parse().unwrap());
        async move { send(&app, req).await }
    };
    let (status, made) = post(serde_json::json!(
        {"name": "GEN_ONE", "length": 24, "charset": "hex", "description": "for ci"}
    ))
    .await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    assert_eq!(made["name"], "GEN_ONE");
    assert!(made["fingerprint"].as_str().is_some_and(|f| !f.is_empty()));
    assert!(made.get("value").is_none());

    let (_, list) = send(&f.app, get_with_auth(CREDS, &f.owner_bearer)).await;
    let view = &list["credentials"][0];
    assert_eq!(view["name"], "GEN_ONE");
    assert_eq!(view["kind"], "secret");
    assert_eq!(view["env"], serde_json::Value::Null);
    assert_eq!(
        view["scope"],
        serde_json::json!({"kind": "workspaces", "workspaces": ["/w/a"]})
    );
    assert_eq!(view["fingerprint"], made["fingerprint"]);

    let (status, _, body) = host_get(&f, &pull_path(&session, "GEN_ONE")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let value = serde_json::from_str::<serde_json::Value>(&body).unwrap()["value"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(value.len(), 24);
    assert!(value.bytes().all(|b| b.is_ascii_hexdigit()));

    let (status, again) = post(serde_json::json!({"name": "GEN_ONE"})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(again["error"], "name_taken");
    for bad in [
        serde_json::json!({"name": "lower"}),
        serde_json::json!({"name": "GEN_TWO", "length": 4}),
        serde_json::json!({"name": "GEN_TWO", "charset": "rot13"}),
        serde_json::json!({"name": "GEN_TWO", "value": "x"}),
    ] {
        let (status, _) = post(bad).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
    let events = security_events(&f.state).await;
    let generated: Vec<_> = events
        .iter()
        .filter(|(k, _)| k == "credential_generated")
        .collect();
    assert_eq!(generated.len(), 1);
    assert!(generated[0].1.contains(&session));
    for (kind, detail) in &events {
        assert!(!detail.contains(&value), "{kind} holds the generated value");
    }
}

#[tokio::test]
async fn generate_without_a_known_workspace_is_refused() {
    let dir = tempdir::TempDir::new("storm-secret-nows").unwrap();
    let (f, session) = running_fixture_in(dir.path(), serde_json::json!({})).await;
    let (status, body) = send(
        &f.app,
        verified_post(&f, &session, serde_json::json!({"name": "GEN_ONE"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "no_workspace");
    let (_, list) = send(&f.app, get_with_auth(CREDS, &f.owner_bearer)).await;
    assert!(list["credentials"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn a_child_in_another_workspace_cannot_pull_its_parents_workspace_secret() {
    let dir = tempdir::TempDir::new("storm-secret-child").unwrap();
    let mut f = gateway_fixture(dir.path()).await;
    let mut hello = f.verified_caps(serde_json::json!({"storm": "/w/a", "other": "/w/b"}));
    hello["workspaces"] = serde_json::json!(["storm", "other"]);
    hello["identity"] = serde_json::json!({"state": "unavailable", "mechanism": "so_peerpidfd", "reason": "ptrace_scope"});
    hello["isolation"] =
        serde_json::json!({"state": "unavailable", "mechanism": null, "reason": "off"});
    hello["execution"] = serde_json::json!({"account": "dewansh", "isolation": "off"});
    hello["child_workspaces"] = serde_json::json!(false);
    hello["credentials"] = serde_json::json!([SECRET]);
    hello["providers"][3]["available"] = serde_json::json!(true);
    hello["sessions"] = serde_json::json!([]);
    let (code, _) = send(
        &f.app,
        post_json_with_auth("/v1/runtime/hello", hello, &f.host_bearer),
    )
    .await;
    assert!(code.is_success(), "{code}");
    let parent = f.launch_on("claude-code").await["id"]
        .as_str()
        .unwrap()
        .to_string();
    f.initialize(&parent, "storm").await;
    f.sent();
    for (name, scope) in [
        ("IN_A", serde_json::json!({"kind": "workspaces", "workspaces": ["/w/a"]})),
        ("EVERYWHERE", serde_json::json!({"kind": "global"})),
    ] {
        let (status, _) = cred_create(&f.app, &f.owner_bearer, cred_secret(name, scope)).await;
        assert_eq!(status, StatusCode::CREATED);
    }
    let started = structured(
        &f.tool(
            &parent,
            "start_agent",
            serde_json::json!({"task": "t", "cwd": "/w/b/x"}),
        )
        .await,
    );
    let child = started["id"].as_str().unwrap().to_string();
    f.report(&child, "running").await;
    let get = |session: &str, name: &str| {
        let mut req = get_with_auth(&pull_path(session, name), &f.host_bearer);
        req.headers_mut()
            .insert("x-storm-identity", "verified".parse().unwrap());
        let app = f.app.clone();
        async move { send(&app, req).await.0 }
    };
    assert_eq!(get(&parent, "IN_A").await, StatusCode::OK);
    assert_eq!(get(&child, "IN_A").await, StatusCode::NOT_FOUND);
    assert_eq!(get(&child, "EVERYWHERE").await, StatusCode::OK);
}

#[tokio::test(flavor = "current_thread")]
async fn pulling_and_generating_never_log_a_value() {
    let dir = tempdir::TempDir::new("storm-secret-logs").unwrap();
    let (f, session) = running_fixture(dir.path()).await;
    let logs = CredLogs::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(logs.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    make(&f, "GLOBAL_ONE", serde_json::json!({"kind": "global"})).await;
    let (status, _, _) = host_get(&f, &pull_path(&session, "GLOBAL_ONE")).await;
    assert_eq!(status, StatusCode::OK);
    host_get(&f, &pull_path(&session, "NO_SUCH")).await;
    send(
        &f.app,
        verified_post(&f, &session, serde_json::json!({"name": "GEN_ONE"})),
    )
    .await;
    let text = String::from_utf8_lossy(&logs.0.lock().unwrap()).to_string();
    assert_no_canary("server logs", &text);
}

#[tokio::test]
async fn a_name_that_is_not_a_name_never_reaches_another_sessions_route() {
    let dir = tempdir::TempDir::new("storm-secret-traversal").unwrap();
    let (f, session) = running_fixture(dir.path()).await;
    make(&f, "GLOBAL_ONE", serde_json::json!({"kind": "global"})).await;
    let other = f.launch("claude-code").await["id"]
        .as_str()
        .unwrap()
        .to_string();
    f.report(&other, "running").await;
    for bad in [
        format!("..%2F..%2F..%2F{other}%2Fcredentials%2Fsecret%2FGLOBAL_ONE"),
        "GLOBAL_ONE%3Fx".to_string(),
        "GLOBAL_ONE%23x".to_string(),
        "%2e%2e".to_string(),
        "GLOBAL_ONE%2f".to_string(),
    ] {
        let (status, _, body) = host_get(&f, &pull_path(&session, &bad)).await;
        assert!(!status.is_success(), "{bad} {status}");
        assert!(!body.contains(CRED_CANARY), "{bad}");
    }
    for bad in ["UPPER", "..%2Fx", "a%2Fb"] {
        let (status, _, body) = host_get(&f, &set_path(&session, bad)).await;
        assert!(!status.is_success(), "{bad} {status} {body}");
    }
}

#[tokio::test]
async fn an_unverified_host_is_served_only_global_and_host_scoped_secrets() {
    let dir = tempdir::TempDir::new("storm-secret-identity").unwrap();
    let (f, session) = running_fixture(dir.path()).await;
    make(&f, "GLOBAL_ONE", serde_json::json!({"kind": "global"})).await;
    make(
        &f,
        "THIS_HOST",
        serde_json::json!({"kind": "hosts", "hosts": [f.host]}),
    )
    .await;
    let in_a = make(
        &f,
        "IN_A",
        serde_json::json!({"kind": "workspaces", "workspaces": ["/w/a"]}),
    )
    .await;
    let one = make(&f, "OTHER_ONE", serde_json::json!({"kind": "global"})).await;
    send(
        &f.app,
        put_json_with_auth(
            "/v1/credential-sets/pair",
            serde_json::json!({"members": [one, in_a]}),
            &f.owner_bearer,
        ),
    )
    .await;
    for (name, want) in [
        ("GLOBAL_ONE", StatusCode::OK),
        ("THIS_HOST", StatusCode::OK),
        ("IN_A", StatusCode::FORBIDDEN),
    ] {
        let (status, _, body) =
            host_get_as(&f, &pull_path(&session, name), "unverified").await;
        assert_eq!(status, want, "{name} {body}");
        assert!(want.is_success() || body.contains("identity_unverified"));
    }
    let (status, _, _) = host_get_as(&f, &set_path(&session, "pair"), "unverified").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _, _) = host_get_as(&f, &pull_path(&session, "IN_A"), "").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "no header counts as unverified");
    let mut req = verified_post(&f, &session, serde_json::json!({"name": "GEN_ONE"}));
    req.headers_mut()
        .insert("x-storm-identity", "unverified".parse().unwrap());
    let (status, body) = send(&f.app, req).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "identity_unverified");
}

#[tokio::test]
async fn generate_is_capped_per_root_session_and_records_its_maker() {
    let dir = tempdir::TempDir::new("storm-secret-cap").unwrap();
    let (f, session) = running_fixture(dir.path()).await;
    for i in 0..GENERATE_PER_ROOT {
        let (status, body) = send(
            &f.app,
            verified_post(&f, &session, serde_json::json!({"name": format!("GEN_{i}")})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    let (status, body) = send(
        &f.app,
        verified_post(&f, &session, serde_json::json!({"name": "ONE_TOO_MANY"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "generate_limit");
    let (_, list) = send(&f.app, get_with_auth(CREDS, &f.owner_bearer)).await;
    let first = &list["credentials"][0];
    assert_eq!(first["created_by"]["session"], session.as_str());
    assert_eq!(first["created_by"]["host"], f.host.as_str());
    let made = make(&f, "BY_HAND", serde_json::json!({"kind": "global"})).await;
    let (_, list) = send(&f.app, get_with_auth(CREDS, &f.owner_bearer)).await;
    let hand = list["credentials"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == made.as_str())
        .unwrap();
    assert_eq!(hand["created_by"], serde_json::Value::Null);
}

#[tokio::test]
async fn a_workspace_scoped_ssh_key_is_offered_and_signed_only_to_a_verified_host() {
    let dir = tempdir::TempDir::new("storm-ssh-identity").unwrap();
    let mut f = sync_fixture(dir.path(), false).await;
    let mut caps = sync_caps(false);
    caps["workspace_paths"] = serde_json::json!({"storm": "/w/a"});
    caps["credentials"] = serde_json::json!(["ssh", "secret"]);
    f.state
        .agent
        .hello(&f.host, serde_json::from_value(caps).unwrap())
        .unwrap();
    let host_key = ssh_host_key(1);
    let (status, created) = cred_create(
        &f.app,
        &f.owner_bearer,
        serde_json::json!({"name": "DEPLOY_KEY", "kind": "ssh",
            "scope": {"kind": "workspaces", "workspaces": ["/w/a"]}, "value": SSH_KEY,
            "ssh": {"allowed_hosts": [known_host(&host_key)]}}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let session = f.launch("claude-code").await["id"]
        .as_str()
        .unwrap()
        .to_string();
    let start = f.start();
    f.report(&session, "running").await;
    let x = SshFixture {
        f,
        session: session.clone(),
        host_key,
        start,
    };

    let keys_path = format!("/v1/runtime/sessions/{session}/credentials/ssh/keys");
    for (identity, offered) in [("verified", 1), ("unverified", 0)] {
        let mut req = get_with_auth(&keys_path, &x.f.host_bearer);
        req.headers_mut()
            .insert("x-storm-identity", identity.parse().unwrap());
        let (status, keys) = send(&x.f.app, req).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(keys["keys"].as_array().unwrap().len(), offered, "{identity}");
    }
    let (_, keys) = send(&x.f.app, get_with_auth(&keys_path, &x.f.host_bearer)).await;
    assert!(
        keys["keys"].as_array().unwrap().is_empty(),
        "no header counts as unverified"
    );

    let sid = [7u8; 32];
    let body = sign_body("DEPLOY_KEY", &x.data(&sid, SSH_PUB), 0, &[x.bind(&sid)]);
    let sign = |identity: Option<&'static str>| {
        let mut req = post_json_with_auth(
            &format!("/v1/runtime/sessions/{session}/credentials/ssh/sign"),
            body.clone(),
            &x.f.host_bearer,
        );
        if let Some(identity) = identity {
            req.headers_mut()
                .insert("x-storm-identity", identity.parse().unwrap());
        }
        let app = x.f.app.clone();
        async move { send(&app, req).await }
    };
    for identity in [Some("unverified"), None] {
        let (status, body) = sign(identity).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "identity_unverified");
    }
    let (status, signed) = sign(Some("verified")).await;
    assert_eq!(status, StatusCode::OK, "{signed}");
    assert!(
        refusals(&x.f.state)
            .await
            .iter()
            .any(|d| d.contains("identity_unverified"))
    );
}
