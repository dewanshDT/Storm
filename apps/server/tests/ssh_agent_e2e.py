#!/usr/bin/env python3
"""A session's ssh keys, end to end (decision 165-3).

A real storm-server, a real storm-runtime, and a session whose process runs
real `ssh` against two throwaway sshd instances on 127.0.0.1, with nothing
but the session's own `SSH_AUTH_SOCK`. The server holds the only copy of the
key and signs. What it proves:
- the key is in scope, so the host gives the session an agent socket (0600);
- ssh logs in to the host whose key the credential allows, and only there;
- the allowed login is audited once (`credential_used`), the other refused
  (`credential_refused`: host_not_allowed);
- the private key is in no file of the session, the host or the server logs.

Skipped when ssh, sshd or ssh-keygen is missing. The system sshd is never
touched.

    SERVER_BIN=… RUNTIME_BIN=… python3 ssh_agent_e2e.py
"""

import json
import os
import shutil
import signal
import socket
import sqlite3
import stat
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import storm_auth  # noqa: E402

SERVER_BIN = os.path.abspath(os.environ.get("SERVER_BIN", "target/debug/storm-server"))
RUNTIME_BIN = os.path.abspath(os.environ.get("RUNTIME_BIN", "../runtime/target/debug/storm-runtime"))
TESTDATA = os.path.join(HERE, "..", "testdata", "ssh")

ok = 0
fail = 0


def check(name, cond, detail=""):
    global ok, fail
    if cond:
        ok += 1
        print(f"  PASS  {name}")
    else:
        fail += 1
        print(f"  FAIL  {name}   {str(detail)[:600]}")


def tool(name):
    for d in ("/usr/bin", "/usr/sbin", "/bin", "/usr/local/bin", "/usr/local/sbin"):
        p = os.path.join(d, name)
        if os.path.exists(p):
            return p
    return shutil.which(name)


def free_port():
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    return port


def wait(predicate, what, timeout=30):
    deadline = time.time() + timeout
    last = None
    while time.time() < deadline:
        try:
            last = predicate()
        except OSError as e:
            last = e
            time.sleep(0.2)
            continue
        if last:
            return last
        time.sleep(0.2)
    raise RuntimeError(f"timed out waiting for {what} (last: {str(last)[:300]})")


def main():
    ssh, sshd, keygen = tool("ssh"), tool("sshd"), tool("ssh-keygen")
    if not (ssh and sshd and keygen):
        print("SKIP  ssh, sshd and ssh-keygen are needed")
        return

    port = free_port()
    base = f"http://127.0.0.1:{port}"
    work = tempfile.mkdtemp(prefix="storm-ssh-e2e-")
    state, host_state = os.path.join(work, "state"), os.path.join(work, "host")
    workspaces = os.path.join(work, "workspaces")
    server_log, runtime_log = os.path.join(work, "server.log"), os.path.join(work, "runtime.log")
    os.makedirs(os.path.join(work, "vaults", "primary"))
    with open(os.path.join(work, "vaults", "primary", "Seed.md"), "w") as f:
        f.write("# Seed\n")
    os.makedirs(os.path.join(workspaces, "ssh"))
    results = os.path.join(workspaces, "ssh")

    def call(method, path, body=None, auth=None):
        data = json.dumps(body).encode() if body is not None else None
        req = urllib.request.Request(f"{base}{path}", data=data, method=method)
        if body is not None:
            req.add_header("content-type", "application/json")
        if auth:
            req.add_header("authorization", auth)
        try:
            with urllib.request.urlopen(req, timeout=15) as r:
                text = r.read()
                return r.status, (json.loads(text) if text else None)
        except urllib.error.HTTPError as e:
            text = e.read()
            try:
                return e.code, json.loads(text)
            except Exception:
                return e.code, text

    # Two sshd instances with their own host keys; the user key is authorized on both.
    sshds = {}
    user = subprocess.run(["id", "-un"], capture_output=True, text=True).stdout.strip()
    user_pub = open(os.path.join(TESTDATA, "ed.pub")).read().strip()
    key_pem = open(os.path.join(TESTDATA, "ed.key")).read()
    known_hosts = []
    for name in ("good", "bad"):
        d = os.path.join(work, f"sshd_{name}")
        os.makedirs(d)
        subprocess.run([keygen, "-q", "-t", "ed25519", "-N", "", "-f", os.path.join(d, "host_key")], check=True)
        pub = open(os.path.join(d, "host_key.pub")).read().strip()
        with open(os.path.join(d, "authorized_keys"), "w") as f:
            f.write(user_pub + "\n")
        p = free_port()
        with open(os.path.join(d, "sshd_config"), "w") as f:
            f.write(f"Port {p}\nListenAddress 127.0.0.1\nHostKey {d}/host_key\n"
                    f"AuthorizedKeysFile {d}/authorized_keys\nPidFile {d}/sshd.pid\n"
                    "UsePAM no\nPasswordAuthentication no\nStrictModes no\nLogLevel ERROR\n")
        known_hosts.append(f"[127.0.0.1]:{p} {pub}")
        sshds[name] = {"port": p, "pub": pub, "dir": d, "proc": None}
        with open(os.path.join(results, f"port_{name}"), "w") as f:
            f.write(str(p))
    kh = os.path.join(work, "known_hosts")
    with open(kh, "w") as f:
        f.write("\n".join(known_hosts) + "\n")

    runner = os.path.join(work, "runner.sh")
    with open(runner, "w") as f:
        f.write(f"""#!/bin/sh
cd "{results}"
echo "$SSH_AUTH_SOCK" > sock
for n in good bad; do
  {ssh} -F /dev/null -o BatchMode=yes -o StrictHostKeyChecking=yes -o UserKnownHostsFile={kh} \\
    -o PreferredAuthentications=publickey -o ConnectTimeout=10 -p "$(cat port_$n)" {user}@127.0.0.1 true \\
    >/dev/null 2>err_$n
  echo $? > rc_$n
done
sleep 600
""")
    os.chmod(runner, 0o755)
    with open(os.path.join(work, "runtime.toml"), "w") as f:
        f.write(f"""workspace_roots = ["{workspaces}"]
forbidden_roots = ["{state}", "{os.path.join(work, 'vaults')}"]
max_sessions = 4

[[providers]]
id = "shell"
command = "{runner}"
""")
    os.environ.pop("STORM_SESSION", None)
    os.environ.pop("STORM_DEVICE", None)

    server = runtime = None
    try:
        for s in sshds.values():
            s["proc"] = subprocess.Popen([sshd, "-D", "-e", "-f", os.path.join(s["dir"], "sshd_config")],
                                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        for s in sshds.values():
            wait(lambda s=s: socket.socket().connect_ex(("127.0.0.1", s["port"])) == 0, "sshd")

        server = subprocess.Popen(
            [SERVER_BIN, "serve", "--vault-root", os.path.join(work, "vaults"), "--state", state,
             "--port", str(port)], stdout=open(server_log, "a"), stderr=subprocess.STDOUT)
        wait(lambda: call("GET", "/v1/health")[0] == 200, "the server")
        owner, _device, _ = storm_auth.sign_in(base, log_path=server_log)

        status, created = call("POST", "/v1/credentials", {
            "name": "DEPLOY_KEY", "kind": "ssh", "scope": {"kind": "global"}, "value": key_pem,
            "ssh": {"allowed_hosts": [f"127.0.0.1 {sshds['good']['pub']}"]}}, auth=owner)
        check("the owner stores the key, allowed to one host's key only", status == 201, created)
        check("its view shows the public key and never the private one",
              "PRIVATE" not in json.dumps(created) and created.get("public_key", "").startswith("ssh-ed25519 "))

        _, issued = call("POST", "/v1/agent/hosts/enrollments", {"server_url": base}, auth=owner)
        enrolled = subprocess.run([RUNTIME_BIN, "enroll", "--state", host_state, "--name", "ssh-host"],
                                  input=(issued["enrollment"] + "\n").encode(), capture_output=True)
        check("storm-runtime enrolls", enrolled.returncode == 0, enrolled.stderr.decode())
        host_id = json.load(open(os.path.join(host_state, "host.json")))["host_id"]
        runtime = subprocess.Popen(
            [RUNTIME_BIN, "serve", "--state", host_state, "--config", os.path.join(work, "runtime.toml")],
            stdout=open(runtime_log, "a"), stderr=subprocess.STDOUT, env={**os.environ, "RUST_LOG": "info"}, cwd=work)

        def host_online():
            _, hosts = call("GET", "/v1/agent/hosts", auth=owner)
            h = next((h for h in hosts or [] if h["id"] == host_id), None)
            return h if h and h["status"] == "online" and h.get("capabilities") else None
        host = wait(host_online, "the host")
        check("the host advertises ssh credentials", "ssh" in host["capabilities"].get("credentials", []),
              host["capabilities"].get("credentials"))

        status, rec = call("POST", "/v1/agent/sessions", {
            "host_id": host_id, "workspace": "ssh", "provider": "shell",
            "terminal": {"cols": 80, "rows": 24}}, auth=owner)
        check("a session starts", status == 200, rec)
        sid = rec["id"]

        def read(name):
            try:
                return open(os.path.join(results, name)).read().strip()
            except OSError:
                return None
        wait(lambda: read("rc_bad") is not None, "both ssh runs")
        sock = read("sock")
        expected = os.path.join(host_state, "sessions", sid, "ssh-agent.sock")
        check("the session's SSH_AUTH_SOCK is its own agent socket", sock == expected, (sock, expected))
        check("the socket is 0600 in a 0700 directory",
              stat.S_IMODE(os.stat(expected).st_mode) == 0o600
              and stat.S_IMODE(os.stat(os.path.dirname(expected)).st_mode) == 0o700)
        check("ssh logs in to the host whose key is allowed", read("rc_good") == "0",
              (read("rc_good"), read("err_good")))
        check("and fails to the host whose key is not", read("rc_bad") not in (None, "0"),
              (read("rc_bad"), read("err_bad")))

        db = sqlite3.connect(f"file:{os.path.join(state, 'auth.db')}?mode=ro", uri=True)
        try:
            events = [(k, json.loads(d)) for k, d in db.execute(
                "SELECT kind, detail FROM security_events WHERE kind LIKE 'credential_%'")]
        finally:
            db.close()
        used = [d for k, d in events if k == "credential_used"]
        refused = [d for k, d in events if k == "credential_refused"]
        check("the login is audited once", len(used) == 1 and used[0]["session"] == sid
              and used[0]["name"] == "DEPLOY_KEY", used)
        check("the other is refused for its host", any(d.get("reason") == "host_not_allowed" for d in refused), refused)

        needle = "BEGIN OPENSSH PRIVATE KEY"
        leaked = []
        for root in (host_state, workspaces, os.path.join(work, "runner.sh")):
            paths = [root] if os.path.isfile(root) else [
                os.path.join(r, f) for r, _, fs in os.walk(root) for f in fs]
            for p in paths:
                try:
                    if os.path.exists(p) and not stat.S_ISSOCK(os.stat(p).st_mode) \
                            and needle.encode() in open(p, "rb").read():
                        leaked.append(p)
                except OSError:
                    pass
        for log in (server_log, runtime_log):
            if needle in open(log, errors="replace").read():
                leaked.append(log)
        check("the private key is in no host file, workspace or log", not leaked, leaked)
        call("POST", f"/v1/agent/sessions/{sid}/end", {}, auth=owner)
        wait(lambda: not os.path.exists(expected), "the socket's removal after the session")
        check("the socket goes with the session", not os.path.exists(expected))
    finally:
        for p in [runtime, server] + [s["proc"] for s in sshds.values()]:
            if p and p.poll() is None:
                p.send_signal(signal.SIGTERM)
                try:
                    p.wait(10)
                except subprocess.TimeoutExpired:
                    p.kill()

    print(f"\n{'=' * 52}\n  {ok} passed, {fail} failed\n{'=' * 52}")
    if fail:
        print(f"  logs kept in {work}")
        sys.exit(1)
    shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    main()
