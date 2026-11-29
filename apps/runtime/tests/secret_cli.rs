//! `storm-runtime secret` as a process, against a stand-in for the host
//! daemon on a Unix socket: what the command runs with, how it exits, and
//! that no value ever leaves in its request.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixListener;
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;

const BIN: &str = env!("CARGO_BIN_EXE_storm-runtime");
const VALUE: &str = "e2e-secret-VALUE-0123";

/// Serves one connection with `answer`; yields the request line it read.
fn host(answer: &'static str) -> (tempfile::TempDir, mpsc::Receiver<String>) {
    let dir = tempfile::tempdir().unwrap();
    let listener = UnixListener::bind(dir.path().join("mcp.sock")).unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line).unwrap();
        let _ = tx.send(line);
        let _ = stream.write_all(answer.as_bytes());
    });
    (dir, rx)
}

fn secret(dir: &tempfile::TempDir, args: &[&str]) -> Output {
    Command::new(BIN)
        .arg("secret")
        .args(args)
        .env("STORM_SESSION_HANDLE", "h_test")
        .env("STORM_MCP_SOCK", dir.path().join("mcp.sock"))
        .env_remove("STORM_MCP_HANDLE")
        .env_remove("STORM_HARNESS_HANDLE")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

const VALUES: &str = "{\"values\":[{\"name\":\"API_KEY\",\"value\":\"e2e-secret-VALUE-0123\"}]}\n";

#[test]
fn run_gives_the_command_the_value_in_its_environment_and_exits_as_it_does() {
    let (dir, request) = host(VALUES);
    let out = dir.path().join("out");
    let script = format!("printf %s \"$API_KEY\" > {}; exit 7", out.display());
    let got = secret(&dir, &["run", "API_KEY", "--", "sh", "-c", &script]);
    assert_eq!(got.status.code(), Some(7), "{got:?}");
    assert_eq!(std::fs::read_to_string(&out).unwrap(), VALUE);
    let line = request.recv().unwrap();
    assert!(!line.contains(VALUE), "{line}");
    assert!(
        line.contains("\"op\":\"get\"") && line.contains("API_KEY"),
        "{line}"
    );
    assert!(!String::from_utf8_lossy(&got.stdout).contains(VALUE));
    assert!(!String::from_utf8_lossy(&got.stderr).contains(VALUE));
}

#[test]
fn run_is_the_command_so_a_signal_is_its_status() {
    let (dir, _request) = host(VALUES);
    let got = secret(&dir, &["run", "API_KEY", "--", "sh", "-c", "kill -TERM $$"]);
    assert_eq!(got.status.signal(), Some(15), "{got:?}");
}

#[test]
fn place_pipe_writes_the_value_to_stdin_without_a_newline() {
    let (dir, _request) = host(VALUES);
    let out = dir.path().join("piped");
    let script = format!("cat > {}", out.display());
    let got = secret(
        &dir,
        &["place", "API_KEY", "--pipe", "--", "sh", "-c", &script],
    );
    assert!(got.status.success(), "{got:?}");
    assert_eq!(std::fs::read_to_string(&out).unwrap(), VALUE);

    let (dir, _request) = host(VALUES);
    let out = dir.path().join("piped");
    let script = format!("cat > {}; exit 3", out.display());
    let got = secret(
        &dir,
        &[
            "place",
            "API_KEY",
            "--pipe",
            "--newline",
            "--",
            "sh",
            "-c",
            &script,
        ],
    );
    assert_eq!(got.status.code(), Some(3));
    assert_eq!(std::fs::read_to_string(&out).unwrap(), format!("{VALUE}\n"));
}

#[test]
fn a_refusal_names_the_credential_runs_nothing_and_exits_2() {
    let (dir, _request) = host(
        "{\"error\":{\"code\":\"not_in_scope\",\"name\":\"API_KEY\",\"message\":\"no such credential is in scope for this session\"}}\n",
    );
    let marker = dir.path().join("ran");
    let script = format!("touch {}", marker.display());
    let got = secret(&dir, &["run", "API_KEY", "--", "sh", "-c", &script]);
    assert_eq!(got.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&got.stderr);
    assert!(
        stderr.contains("API_KEY") && stderr.contains("not_in_scope"),
        "{stderr}"
    );
    assert!(!marker.exists());
}

#[test]
fn generate_prints_only_the_name_and_fingerprint() {
    let (dir, request) =
        host("{\"created\":{\"name\":\"GEN_ONE\",\"fingerprint\":\"ab12cd34\"}}\n");
    let got = secret(&dir, &["generate", "GEN_ONE", "--length", "24"]);
    assert!(got.status.success(), "{got:?}");
    assert_eq!(
        String::from_utf8_lossy(&got.stdout),
        "created GEN_ONE (fingerprint ab12cd34)\n"
    );
    assert!(request.recv().unwrap().contains("\"op\":\"generate\""));
}

#[test]
fn a_bad_name_is_refused_before_anything_is_sent() {
    let dir = tempfile::tempdir().unwrap();
    let got = secret(&dir, &["run", "bad name", "--", "true"]);
    assert_eq!(got.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&got.stderr).contains("bad_name"));
}

#[test]
fn an_older_host_that_closes_without_an_answer_is_named() {
    let (dir, _request) = host("");
    let got = secret(&dir, &["run", "API_KEY", "--", "true"]);
    assert_eq!(got.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&got.stderr).contains("doesn't support credentials yet"),
        "{got:?}"
    );
}

#[test]
fn outside_a_session_it_says_so() {
    let mut cmd = Command::new(BIN);
    let mut out = String::new();
    let mut child = cmd
        .args(["secret", "run", "API_KEY", "--", "true"])
        .env_remove("STORM_SESSION_HANDLE")
        .env_remove("STORM_MCP_HANDLE")
        .env_remove("STORM_HARNESS_HANDLE")
        .env_remove("STORM_MCP_SOCK")
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut out)
        .unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(2));
    assert!(out.contains("not_in_a_session"), "{out}");
}
