// Decision 165-4 on the host: the secret line on the daemon socket, the pull,
// and the redaction of what it delivered. Included by `host.rs`'s tests for
// the host's private state.

use std::io::Write as _;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

const CANARY: &str = "canary-VALUE-0123456789";
const SESSION: &str = "ags_SECRET";
const HANDLE: &str = "h_secret";
const MARK: &str = "\u{2039}redacted:API_KEY\u{203a}";

/// (method, path, identity header, body)
type Hits = Arc<Mutex<Vec<(String, String, String, String)>>>;

async fn stub() -> (String, Hits) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let hits: Hits = Arc::default();
    let record = hits.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut conn, _)) = listener.accept().await else {
                return;
            };
            let record = record.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let head_end = loop {
                    let n = conn.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break at + 4;
                    }
                };
                let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                let lower = head.to_lowercase();
                let header = |name: &str| {
                    lower
                        .lines()
                        .find_map(|l| l.strip_prefix(name))
                        .unwrap_or("")
                        .trim()
                        .to_string()
                };
                let len: usize = header("content-length:").parse().unwrap_or(0);
                while buf.len() < head_end + len {
                    let n = conn.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                let body = String::from_utf8_lossy(&buf[head_end..head_end + len]).to_string();
                let identity = header("x-storm-identity:");
                let mut words = head.split_whitespace();
                let (method, path) = (
                    words.next().unwrap_or("").to_string(),
                    words.next().unwrap_or("").to_string(),
                );
                record
                    .lock()
                    .unwrap()
                    .push((method.clone(), path.clone(), identity, body));
                let (status, body) = match (method.as_str(), path.rsplit('/').next().unwrap()) {
                    ("GET", "API_KEY") => (
                        200,
                        format!(r#"{{"name":"API_KEY","kind":"secret","value":"{CANARY}"}}"#),
                    ),
                    ("GET", "MISSING") => (
                        404,
                        r#"{"error":"not_in_scope","message":"MISSING: no such credential is in scope for this session"}"#.into(),
                    ),
                    ("GET", "OLD") => (404, String::new()),
                    ("GET", "pair") => (
                        200,
                        format!(
                            r#"{{"set":"pair","members":[{{"name":"API_KEY","kind":"secret","value":"{CANARY}"}},{{"name":"SHORT","kind":"secret","value":"abc"}}]}}"#
                        ),
                    ),
                    ("POST", "place") => (
                        200,
                        r#"{"status":"placed","created":false,"backup_path":"/srv/.env.storm-bak-1","host":"app.example","path":"/srv/.env","var":"APP_TOKEN"}"#.into(),
                    ),
                    ("POST", "secret") => (
                        201,
                        r#"{"name":"GEN_ONE","fingerprint":"ab12cd34"}"#.into(),
                    ),
                    _ => (500, String::new()),
                };
                let reply = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = conn.write_all(reply.as_bytes()).await;
            });
        }
    });
    (url, hits)
}

async fn secret_host() -> (Arc<Host>, Hits, Arc<Events>, tempfile::TempDir) {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (url, hits) = stub().await;
    let state = tempfile::tempdir().unwrap();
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
    let host = Host::new(state.path(), toml::from_str("").unwrap()).unwrap();
    // A socket pair's peer is this test, which no session leads.
    host.peer_identity.downgrade("ptrace_scope");
    *host.token.write().await = Some("sht_test".into());
    host.link_up.send_replace(true);
    let events = Arc::new(Events::new(
        1 << 20,
        false,
        crate::harness::Hooks::default(),
        false,
    ));
    host.harness_handles.lock().unwrap().insert(
        HANDLE.into(),
        (SESSION.into(), "claude-code".into(), events.clone()),
    );
    (host, hits, events, state)
}

/// One line to the daemon over a socket pair; its one-line answer.
async fn ask(host: &Arc<Host>, line: serde_json::Value) -> serde_json::Value {
    let (mut client, server) = tokio::net::UnixStream::pair().unwrap();
    tokio::spawn(host.clone().bridge_connection(server, None));
    let mut bytes = serde_json::to_vec(&line).unwrap();
    bytes.push(b'\n');
    client.write_all(&bytes).await.unwrap();
    let mut answer = String::new();
    client.read_to_string(&mut answer).await.unwrap();
    serde_json::from_str(answer.trim()).unwrap()
}

fn get(handle: &str, names: &[&str]) -> serde_json::Value {
    json!({"handle": handle, "secret": {"op": "get", "names": names}})
}

fn ring(events: &Events) -> String {
    match events.ring.lock().unwrap().read(0, 1 << 20) {
        Read::Data { bytes, .. } => String::from_utf8(bytes).unwrap(),
        _ => String::new(),
    }
}

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Logs {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Logs {
    type Writer = Logs;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

#[tokio::test]
async fn a_known_handle_gets_the_value_and_its_output_is_redacted() {
    let logs = Logs::default();
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(logs.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::TRACE)
            .finish(),
    );
    let (host, hits, events, _state) = secret_host().await;
    let answer = ask(&host, get(HANDLE, &["API_KEY"])).await;
    assert_eq!(answer["values"][0]["name"], "API_KEY");
    assert_eq!(answer["values"][0]["value"], CANARY);
    assert_eq!(hits.lock().unwrap().len(), 1);
    assert!(hits.lock().unwrap()[0].1.ends_with("/sessions/ags_SECRET/credentials/secret/API_KEY"));

    let before = ring(&events);
    events.output(format!("echo {CANARY} done\r\n").as_bytes());
    let (a, b) = CANARY.split_at(9);
    events.output(format!("again {a}").as_bytes());
    events.output(format!("{b} end\r\n").as_bytes());
    events.output(b"plain\r\n");
    let shown = ring(&events);
    assert_eq!(
        shown[before.len()..],
        format!("echo {MARK} done\r\nagain {MARK} end\r\nplain\r\n")
    );
    assert!(!String::from_utf8_lossy(&logs.0.lock().unwrap()).contains(CANARY));
}

#[tokio::test]
async fn a_held_back_prefix_is_released_when_the_output_goes_idle() {
    let (host, _hits, events, _state) = secret_host().await;
    ask(&host, get(HANDLE, &["API_KEY"])).await;
    events.output(b"ok ");
    assert_eq!(ring(&events), "ok ");
    events.output(&CANARY.as_bytes()[..6]);
    assert_eq!(ring(&events), "ok ");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(ring(&events), format!("ok {}", &CANARY[..6]));
    events.output(&CANARY.as_bytes()[..6]);
    events.ended(SessionEnd::Stopped);
    assert!(ring(&events).ends_with(&CANARY[..6]));
}

#[tokio::test]
async fn a_set_is_delivered_whole_and_a_short_member_is_not_redacted() {
    let (host, _hits, events, _state) = secret_host().await;
    let answer = ask(
        &host,
        json!({"handle": HANDLE, "secret": {"op": "get_set", "set": "pair"}}),
    )
    .await;
    assert_eq!(answer["values"].as_array().unwrap().len(), 2);
    events.output(b"abc is short\r\n");
    assert_eq!(ring(&events), "abc is short\r\n");
}

#[tokio::test]
async fn a_wrong_handle_is_refused_and_asks_the_server_for_nothing() {
    let (host, hits, events, _state) = secret_host().await;
    let answer = ask(&host, get("h_other", &["API_KEY"])).await;
    assert_eq!(answer, json!({"storm_error": "not_granted"}));
    assert!(hits.lock().unwrap().is_empty());
    events.output(CANARY.as_bytes());
    assert_eq!(ring(&events), CANARY, "nothing was delivered, so nothing is redacted");
}

#[tokio::test]
async fn a_refusal_names_the_credential_and_the_reason_and_old_servers_say_so() {
    let (host, _hits, _events, _state) = secret_host().await;
    let answer = ask(&host, get(HANDLE, &["API_KEY", "MISSING"])).await;
    assert_eq!(answer["error"]["code"], "not_in_scope");
    assert_eq!(answer["error"]["name"], "MISSING");
    assert!(answer["error"]["message"].as_str().unwrap().contains("in scope"));
    assert!(answer.get("values").is_none());

    let answer = ask(&host, get(HANDLE, &["OLD"])).await;
    assert_eq!(answer["error"]["code"], "unsupported");
    assert_eq!(
        answer["error"]["message"],
        "this Storm server doesn't support credentials; update it"
    );
}

#[tokio::test]
async fn generate_returns_only_the_name_and_fingerprint() {
    let (host, hits, _events, _state) = secret_host().await;
    *host.credential_identity_forced.lock().unwrap() = Some(true);
    let answer = ask(
        &host,
        json!({"handle": HANDLE, "secret": {"op": "generate", "name": "GEN_ONE", "length": 24}}),
    )
    .await;
    assert_eq!(
        answer,
        json!({"created": {"name": "GEN_ONE", "fingerprint": "ab12cd34"}})
    );
    let hits = hits.lock().unwrap();
    assert_eq!(hits[0].0, "POST");
    assert_eq!(hits[0].2, "verified");
    let sent: serde_json::Value = serde_json::from_str(&hits[0].3).unwrap();
    assert_eq!(sent, json!({"name": "GEN_ONE", "length": 24}), "no op key, only what the server reads");
}

#[tokio::test]
async fn read_output_and_the_ring_never_hold_a_delivered_value() {
    let (host, _hits, events, _state) = secret_host().await;
    ask(&host, get(HANDLE, &["API_KEY"])).await;
    let b64 = data_encoding::BASE64.encode(CANARY.as_bytes());
    events.output(format!("{CANARY}\r\n{b64}\r\n").as_bytes());
    events.ended(SessionEnd::Stopped);
    let all = ring(&events);
    assert!(!all.contains(CANARY) && !all.contains(&b64), "{all}");
    let _ = std::io::stderr().flush();
}

#[tokio::test]
async fn the_host_advertises_the_secret_capability() {
    let (host, _hits, _events, _state) = secret_host().await;
    assert_eq!(
        host.capabilities()["credentials"],
        json!(["ssh", "secret", "http"])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plain_shell_session_has_its_own_handle_and_can_ask_for_a_secret() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (url, hits) = stub().await;
    let state = tempfile::tempdir().unwrap();
    let roots = tempfile::tempdir().unwrap();
    std::fs::create_dir(roots.path().join("w")).unwrap();
    let out = roots.path().join("out");
    std::fs::create_dir(&out).unwrap();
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
    let script = format!(
        "env > {o}/env.tmp; mv {o}/env.tmp {o}/env; exec sleep 1000",
        o = out.display()
    );
    let toml = format!(
        "workspace_roots = [{:?}]\n[[providers]]\nid = \"shell\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", {script:?}]\n",
        roots.path().display().to_string()
    );
    let host = Host::new(state.path(), toml::from_str(&toml).unwrap()).unwrap();
    host.peer_identity.downgrade("ptrace_scope");
    *host.token.write().await = Some("sht_test".into());
    host.link_up.send_replace(true);
    host.clone()
        .handle(synced_start("ags_SHELL", "shell", None))
        .await;
    let env_file = out.join("env");
    for _ in 0..100 {
        if env_file.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let env = std::fs::read_to_string(&env_file).unwrap();
    let var = |name: &str| {
        env.lines()
            .find_map(|l| l.strip_prefix(&format!("{name}=")))
            .map(str::to_string)
    };
    let handle = var(crate::secret::HANDLE_ENV).expect("a session handle in the env");
    assert!(var(crate::mcp::SOCKET_ENV).is_some());

    let answer = ask(&host, get(&handle, &["API_KEY"])).await;
    assert_eq!(answer["values"][0]["value"], CANARY);
    assert!(hits.lock().unwrap()[0].1.contains("/sessions/ags_SHELL/"));
    assert_eq!(
        ask(&host, get("h_other", &["API_KEY"])).await,
        json!({"storm_error": "not_granted"})
    );
    host.forget_mcp("ags_SHELL");
    assert_eq!(
        ask(&host, get(&handle, &["API_KEY"])).await,
        json!({"storm_error": "not_granted"})
    );
    host.shutdown(Duration::from_millis(200)).await;
}

#[tokio::test]
async fn an_unverified_host_reports_it_and_will_not_generate() {
    let (host, hits, _events, _state) = secret_host().await;
    *host.credential_identity_forced.lock().unwrap() = Some(false);
    ask(&host, get(HANDLE, &["API_KEY"])).await;
    assert_eq!(hits.lock().unwrap()[0].2, "unverified");
    let answer = ask(
        &host,
        json!({"handle": HANDLE, "secret": {"op": "generate", "name": "GEN_ONE"}}),
    )
    .await;
    assert_eq!(answer["error"]["code"], "identity_unverified");
    assert_eq!(hits.lock().unwrap().len(), 1, "no generate request was made");
    *host.credential_identity_forced.lock().unwrap() = Some(true);
    ask(&host, get(HANDLE, &["API_KEY"])).await;
    assert_eq!(hits.lock().unwrap()[1].2, "verified");
}

#[tokio::test]
async fn a_name_that_could_climb_the_path_is_refused_without_a_server_call() {
    let (host, hits, events, _state) = secret_host().await;
    let many: Vec<String> = (0..65).map(|i| format!("K_{i}")).collect();
    for names in [
        vec!["../../../ags_B/credentials/secret/X".to_string()],
        vec!["API_KEY?x=1".into()],
        vec!["API_KEY#x".into()],
        vec!["API_KEY%2f..".into()],
        vec!["api_key".into()],
        vec!["API_KEY/..".into()],
        vec!["API_KEY".into(), "BAD NAME".into()],
        many,
        vec![],
    ] {
        let answer = ask(
            &host,
            json!({"handle": HANDLE, "secret": {"op": "get", "names": names}}),
        )
        .await;
        assert_eq!(answer["error"]["code"], "bad_name", "{names:?}");
    }
    for set in ["../x", "Pair", "a/b", "a?b", ""] {
        let answer = ask(
            &host,
            json!({"handle": HANDLE, "secret": {"op": "get_set", "set": set}}),
        )
        .await;
        assert_eq!(answer["error"]["code"], "bad_name", "{set}");
    }
    let answer = ask(
        &host,
        json!({"handle": HANDLE, "secret": {"op": "generate", "name": "../x"}}),
    )
    .await;
    assert_eq!(answer["error"]["code"], "bad_name");
    assert!(hits.lock().unwrap().is_empty());
    events.output(CANARY.as_bytes());
    assert_eq!(ring(&events), CANARY);
}

#[tokio::test]
async fn texts_bound_for_the_server_are_scrubbed_of_delivered_values() {
    let (host, _hits, events, _state) = secret_host().await;
    ask(&host, get(HANDLE, &["API_KEY"])).await;
    assert_eq!(
        events.scrub(&format!("it said {CANARY}!")),
        format!("it said {MARK}!")
    );
}

fn place_op(patch: serde_json::Value) -> serde_json::Value {
    let mut op = json!({"op": "place", "name": "API_KEY",
        "target": {"user": "deploy", "host": "app.example", "port": 22, "path": "/srv/.env"},
        "var": "APP_TOKEN", "quote": "none"});
    for (k, v) in patch.as_object().unwrap() {
        op[k] = v.clone();
    }
    json!({"handle": HANDLE, "secret": op})
}

#[tokio::test]
async fn a_placement_asks_the_server_and_the_host_never_holds_the_value() {
    let (host, hits, events, _state) = secret_host().await;
    let answer = ask(&host, place_op(json!({"mode": "640", "with": "DEPLOY"}))).await;
    assert_eq!(answer["placed"]["status"], "placed", "{answer}");
    assert_eq!(answer["placed"]["backup_path"], "/srv/.env.storm-bak-1");
    let hits = hits.lock().unwrap();
    assert_eq!(hits.len(), 1);
    let (method, path, identity, body) = &hits[0];
    assert_eq!(method, "POST");
    assert!(path.ends_with("/sessions/ags_SECRET/credentials/secret/API_KEY/place"), "{path}");
    assert_eq!(identity, "unverified");
    let body: serde_json::Value = serde_json::from_str(body).unwrap();
    assert_eq!(body["target"]["user"], "deploy");
    assert_eq!(body["mode"], "640");
    assert_eq!(body["with"], "DEPLOY");
    assert_eq!(body["quote"], "none");
    assert!(body.get("value").is_none());
    events.output(CANARY.as_bytes());
    assert_eq!(ring(&events), CANARY);
}

#[tokio::test]
async fn a_malformed_placement_is_refused_without_a_server_call() {
    let (host, hits, _events, _state) = secret_host().await;
    let target = |user: &str, host: &str, port: u16, path: &str| {
        json!({"target": {"user": user, "host": host, "port": port, "path": path}})
    };
    for (patch, code) in [
        (json!({"name": "../x"}), "bad_name"),
        (json!({"with": "lower"}), "bad_name"),
        (target("", "h", 22, "/x"), "bad_target"),
        (target("u", "h/../x", 22, "/x"), "bad_target"),
        (target("u", "h", 0, "/x"), "bad_target"),
        (target("u", "h", 22, "x"), "bad_target"),
        (target("u", "h", 22, "/a\nb"), "bad_target"),
        (json!({"var": "A-B"}), "bad_var"),
        (json!({"mode": "4755"}), "bad_mode"),
        (json!({"mode": "0600"}), "bad_mode"),
        (json!({"quote": "weird"}), "bad_quote"),
    ] {
        let answer = ask(&host, place_op(patch.clone())).await;
        assert_eq!(answer["error"]["code"], code, "{patch}");
    }
    assert!(hits.lock().unwrap().is_empty());
}
