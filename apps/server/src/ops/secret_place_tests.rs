// Decision 165-5's host-tier `place` route. Included by `api.rs`'s test
// module for its helpers; the success path needs a real sshd and is in
// `tests/secret_place_e2e.py`.

use super::secret_host_tests::{make, refusals, running_fixture};
use super::*;
use axum::http::StatusCode;

const HOST_KEY: &str = include_str!("../../testdata/ssh/ed.key");
const HOST_PUB: &str = include_str!("../../testdata/ssh/ed.pub");
const OTHER_PUB: &str = include_str!("../../testdata/ssh/ed_enc.pub");

fn place_path(session: &str, name: &str) -> String {
    format!("/v1/runtime/sessions/{session}/credentials/secret/{name}/place")
}

fn target(port: u16) -> serde_json::Value {
    serde_json::json!({"user": "deploy", "host": "127.0.0.1", "port": port, "path": "/srv/app/.env"})
}

fn body(port: u16) -> serde_json::Value {
    serde_json::json!({"target": target(port), "var": "APP_TOKEN"})
}

async fn place_as(
    f: &SyncFixture,
    session: &str,
    name: &str,
    body: serde_json::Value,
    identity: &str,
) -> (StatusCode, serde_json::Value) {
    let mut req = post_json_with_auth(&place_path(session, name), body, &f.host_bearer);
    req.headers_mut()
        .insert("x-storm-identity", identity.parse().unwrap());
    send(&f.app, req).await
}

async fn place(
    f: &SyncFixture,
    session: &str,
    name: &str,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    place_as(f, session, name, body, "verified").await
}

fn pub_line(key: &str, host_port: &str) -> String {
    let mut parts = key.split_whitespace();
    format!("{host_port} {} {}", parts.next().unwrap(), parts.next().unwrap())
}

async fn ssh_cred(f: &SyncFixture, name: &str, scope: serde_json::Value, lines: Vec<String>) {
    let (status, body) = cred_create(
        &f.app,
        &f.owner_bearer,
        serde_json::json!({"name": name, "kind": "ssh", "scope": scope, "value": SSH_KEY,
            "ssh": {"allowed_hosts": lines}}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

struct FakeSshd {
    port: u16,
}

/// Accepts connections, completes the handshake with the test ed25519 key as
/// its host key, and refuses every login.
async fn fake_sshd() -> FakeSshd {
    struct Refuses;
    impl russh::server::Handler for Refuses {
        type Error = russh::Error;
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = std::sync::Arc::new(russh::server::Config {
        keys: vec![russh::keys::decode_secret_key(HOST_KEY, None).unwrap()],
        auth_rejection_time: std::time::Duration::from_millis(1),
        auth_rejection_time_initial: Some(std::time::Duration::from_millis(1)),
        ..Default::default()
    });
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let config = config.clone();
            tokio::spawn(async move {
                if let Ok(session) = russh::server::run_stream(config, stream, Refuses).await {
                    let _ = session.await;
                }
            });
        }
    });
    FakeSshd { port }
}

fn closed_port() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
}

async fn assert_clean(f: &SyncFixture) {
    for (kind, detail) in security_events(&f.state).await {
        assert_no_canary(&kind, &detail);
    }
}

#[tokio::test]
async fn a_placement_needs_a_secret_and_an_ssh_credential_in_scope() {
    let dir = tempdir::TempDir::new("storm-place-scope").unwrap();
    let (f, session) = running_fixture(dir.path()).await;
    let global = serde_json::json!({"kind": "global"});
    let port = closed_port();
    make(&f, "API_KEY", global.clone()).await;
    make(
        &f,
        "WS_KEY",
        serde_json::json!({"kind": "workspaces", "workspaces": ["/w/a"]}),
    )
    .await;
    make(
        &f,
        "OUT_KEY",
        serde_json::json!({"kind": "workspaces", "workspaces": ["/w/b"]}),
    )
    .await;
    let line = pub_line(HOST_PUB, &format!("[127.0.0.1]:{port}"));
    ssh_cred(&f, "DEPLOY", global.clone(), vec![line.clone()]).await;

    for (name, status, code) in [
        ("OUT_KEY", StatusCode::NOT_FOUND, "not_in_scope"),
        ("NO_SUCH", StatusCode::NOT_FOUND, "not_in_scope"),
        ("lower", StatusCode::NOT_FOUND, "not_in_scope"),
        ("DEPLOY", StatusCode::CONFLICT, "wrong_kind"),
    ] {
        let (got, out) = place(&f, &session, name, body(port)).await;
        assert_eq!((got, out["error"].as_str()), (status, Some(code)), "{name}");
    }

    let (status, out) = place_as(&f, &session, "WS_KEY", body(port), "unverified").await;
    assert_eq!((status, out["error"].as_str()), (StatusCode::FORBIDDEN, Some("identity_unverified")));

    let elsewhere = serde_json::json!({"target": {"user": "deploy", "host": "other.example", "port": 22,
        "path": "/srv/.env"}, "var": "X"});
    let (status, out) = place(&f, &session, "API_KEY", elsewhere).await;
    assert_eq!((status, out["error"].as_str()), (StatusCode::NOT_FOUND, Some("no_ssh_credential")));

    let mut named = body(port);
    named["with"] = "NOPE".into();
    let (status, out) = place(&f, &session, "API_KEY", named).await;
    assert_eq!((status, out["error"].as_str()), (StatusCode::NOT_FOUND, Some("no_ssh_credential")));

    ssh_cred(
        &f,
        "OTHER_HOST",
        global,
        vec![pub_line(HOST_PUB, "[elsewhere.example]:22")],
    )
    .await;
    let mut named = body(port);
    named["with"] = "OTHER_HOST".into();
    let (status, out) = place(&f, &session, "API_KEY", named).await;
    assert_eq!((status, out["error"].as_str()), (StatusCode::FORBIDDEN, Some("host_key_not_allowed")));

    let refused = refusals(&f.state).await;
    for reason in ["not_in_scope", "wrong_kind", "identity_unverified", "no_ssh_credential", "host_key_not_allowed"] {
        assert!(refused.iter().any(|d| d.contains(reason)), "{reason}: {refused:?}");
    }
    assert_clean(&f).await;
}

#[tokio::test]
async fn a_workspace_scoped_ssh_credential_is_not_used_when_identity_is_unverified() {
    let dir = tempdir::TempDir::new("storm-place-ssh-identity").unwrap();
    let (f, session) = running_fixture(dir.path()).await;
    let port = closed_port();
    make(&f, "API_KEY", serde_json::json!({"kind": "global"})).await;
    ssh_cred(
        &f,
        "WS_DEPLOY",
        serde_json::json!({"kind": "workspaces", "workspaces": ["/w/a"]}),
        vec![pub_line(HOST_PUB, &format!("[127.0.0.1]:{port}"))],
    )
    .await;
    let (status, out) = place_as(&f, &session, "API_KEY", body(port), "unverified").await;
    assert_eq!((status, out["error"].as_str()), (StatusCode::NOT_FOUND, Some("no_ssh_credential")));
    let mut named = body(port);
    named["with"] = "WS_DEPLOY".into();
    let (status, out) = place_as(&f, &session, "API_KEY", named, "unverified").await;
    assert_eq!((status, out["error"].as_str()), (StatusCode::FORBIDDEN, Some("identity_unverified")));
}

#[tokio::test]
async fn malformed_bodies_and_unquotable_values_are_refused_before_any_connection() {
    let dir = tempdir::TempDir::new("storm-place-bad").unwrap();
    let (f, session) = running_fixture(dir.path()).await;
    let port = closed_port();
    make(&f, "API_KEY", serde_json::json!({"kind": "global"})).await;
    ssh_cred(
        &f,
        "DEPLOY",
        serde_json::json!({"kind": "global"}),
        vec![pub_line(HOST_PUB, &format!("[127.0.0.1]:{port}"))],
    )
    .await;
    let with = |key: &str, value: serde_json::Value| {
        let mut b = body(port);
        b[key] = value;
        b
    };
    for (bad, code) in [
        (with("var", "1X".into()), "bad_var"),
        (with("var", "A B".into()), "bad_var"),
        (with("mode", "4755".into()), "bad_mode"),
        (with("mode", "rw".into()), "bad_mode"),
        (with("quote", "backtick".into()), "bad_quote"),
        (with("with", "lower".into()), "bad_name"),
        (with("extra", 1.into()), "bad_request_body"),
        (
            with("target", serde_json::json!({"user": "", "host": "h", "port": 22, "path": "/x"})),
            "bad_target",
        ),
        (
            with("target", serde_json::json!({"user": "u", "host": "h;x", "port": 22, "path": "/x"})),
            "bad_target",
        ),
        (
            with("target", serde_json::json!({"user": "u", "host": "h", "port": 22, "path": "rel"})),
            "bad_target",
        ),
        (
            with("target", serde_json::json!({"user": "u", "host": "h", "port": 22, "path": "/a\nb"})),
            "bad_target",
        ),
    ] {
        let (status, out) = place(&f, &session, "API_KEY", bad).await;
        assert_eq!(
            (status, out["error"].as_str()),
            (StatusCode::BAD_REQUEST, Some(code))
        );
    }

    let (status, created) = cred_create(
        &f.app,
        &f.owner_bearer,
        serde_json::json!({"name": "MULTILINE", "kind": "secret", "scope": {"kind": "global"},
            "value": "line one\nline two"}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let (status, out) = place(&f, &session, "MULTILINE", body(port)).await;
    assert_eq!(
        (status, out["error"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("value_unquotable"))
    );
    assert!(!out.to_string().contains("line one"), "{out}");
    assert_clean(&f).await;
}

#[tokio::test]
async fn the_hosts_key_must_be_one_the_credential_allows_before_anything_is_sent() {
    let dir = tempdir::TempDir::new("storm-place-hostkey").unwrap();
    let (f, session) = running_fixture(dir.path()).await;
    let sshd = fake_sshd().await;
    make(&f, "API_KEY", serde_json::json!({"kind": "global"})).await;
    let at = format!("[127.0.0.1]:{}", sshd.port);
    ssh_cred(
        &f,
        "WRONG_KEY",
        serde_json::json!({"kind": "global"}),
        vec![pub_line(OTHER_PUB, &at)],
    )
    .await;
    let (status, out) = place(&f, &session, "API_KEY", body(sshd.port)).await;
    assert_eq!(
        (status, out["error"].as_str()),
        (StatusCode::FORBIDDEN, Some("host_key_not_allowed")),
        "{out}"
    );
    ssh_cred(
        &f,
        "RIGHT_KEY",
        serde_json::json!({"kind": "global"}),
        vec![pub_line(HOST_PUB, &at)],
    )
    .await;
    let mut named = body(sshd.port);
    named["with"] = "RIGHT_KEY".into();
    let (status, out) = place(&f, &session, "API_KEY", named).await;
    assert_eq!(
        (status, out["error"].as_str()),
        (StatusCode::BAD_GATEWAY, Some("auth_failed")),
        "{out}"
    );
    assert_clean(&f).await;
    assert!(
        refusals(&f.state)
            .await
            .iter()
            .any(|d| d.contains("host_key_not_allowed"))
    );
}

#[tokio::test]
async fn an_unreachable_host_and_a_flood_are_refused() {
    let dir = tempdir::TempDir::new("storm-place-flood").unwrap();
    let (f, session) = running_fixture(dir.path()).await;
    let port = closed_port();
    make(&f, "API_KEY", serde_json::json!({"kind": "global"})).await;
    ssh_cred(
        &f,
        "DEPLOY",
        serde_json::json!({"kind": "global"}),
        vec![pub_line(HOST_PUB, &format!("[127.0.0.1]:{port}"))],
    )
    .await;
    let (status, out) = place(&f, &session, "API_KEY", body(port)).await;
    assert_eq!(
        (status, out["error"].as_str()),
        (StatusCode::BAD_GATEWAY, Some("connect_failed"))
    );
    for _ in 1..crate::ops::secret_host::PLACES_PER_WINDOW {
        place(&f, &session, "API_KEY", body(port)).await;
    }
    let (status, out) = place(&f, &session, "API_KEY", body(port)).await;
    assert_eq!(
        (status, out["error"].as_str()),
        (StatusCode::TOO_MANY_REQUESTS, Some("rate_limited"))
    );
    assert_clean(&f).await;
}

#[tokio::test]
async fn another_tier_cannot_place() {
    let dir = tempdir::TempDir::new("storm-place-tier").unwrap();
    let (f, session) = running_fixture(dir.path()).await;
    make(&f, "API_KEY", serde_json::json!({"kind": "global"})).await;
    let (status, _) = send(
        &f.app,
        post_json_with_auth(&place_path(&session, "API_KEY"), body(22), &f.owner_bearer),
    )
    .await;
    assert!(!status.is_success());
}
