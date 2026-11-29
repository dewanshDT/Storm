#!/usr/bin/env python3
"""A session's HTTP credential, end to end (decision 165-6).

A real storm-server, a real storm-runtime, and a session whose process runs
real `curl` against its `$STORM_CRED_X` base URL, with a local echo server as
the upstream. The server holds the only copy of the token. What it proves:
- the host advertises http credentials and the session's environment has the
  broker's base URL (not the token);
- the upstream receives the bearer the server attached, over the agent's own
  Authorization header;
- the echo's answer, which repeats the header, reaches the session redacted;
- the token is in no file of the session, the host or the logs;
- the use is audited once.

Skipped when curl is missing.

    SERVER_BIN=… RUNTIME_BIN=… python3 http_broker_e2e.py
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
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import storm_auth  # noqa: E402

SERVER_BIN = os.path.abspath(os.environ.get("SERVER_BIN", "target/debug/storm-server"))
RUNTIME_BIN = os.path.abspath(os.environ.get("RUNTIME_BIN", "../runtime/target/debug/storm-runtime"))
TOKEN = "e2e-canary-tok-165-6-0123456789abcdef"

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


class Echo(BaseHTTPRequestHandler):
    seen = []

    def _answer(self):
        length = int(self.headers.get("content-length") or 0)
        body = self.rfile.read(length).decode() if length else ""
        Echo.seen.append({"path": self.path, "authorization": self.headers.get("authorization"), "body": body})
        out = json.dumps({"path": self.path, "headers": dict(self.headers), "body": body}).encode()
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(out)))
        self.end_headers()
        self.wfile.write(out)

    do_GET = do_POST = _answer

    def log_message(self, *a):
        pass


def main():
    curl = tool("curl")
    if not curl:
        print("SKIP  curl is needed")
        return

    echo = ThreadingHTTPServer(("127.0.0.1", 0), Echo)
    threading.Thread(target=echo.serve_forever, daemon=True).start()
    echo_base = f"http://127.0.0.1:{echo.server_address[1]}"

    port = free_port()
    base = f"http://127.0.0.1:{port}"
    work = tempfile.mkdtemp(prefix="storm-http-e2e-")
    state, host_state = os.path.join(work, "state"), os.path.join(work, "host")
    workspaces = os.path.join(work, "workspaces")
    server_log, runtime_log = os.path.join(work, "server.log"), os.path.join(work, "runtime.log")
    os.makedirs(os.path.join(work, "vaults", "primary"))
    with open(os.path.join(work, "vaults", "primary", "Seed.md"), "w") as f:
        f.write("# Seed\n")
    os.makedirs(os.path.join(workspaces, "http"))
    results = os.path.join(workspaces, "http")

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

    runner = os.path.join(work, "runner.sh")
    with open(runner, "w") as f:
        f.write(f"""#!/bin/sh
cd "{results}"
echo "$STORM_CRED_X" > url
{curl} -s -H 'Authorization: Bearer agent-own' "$STORM_CRED_X/echo?a=1" > get.out 2>get.err
echo $? > get.rc
{curl} -s -X POST -H 'content-type: text/plain' --data "token is {TOKEN}" "$STORM_CRED_X/post" > post.out 2>post.err
echo $? > post.rc
{curl} -s -o /dev/null -w '%{{http_code}}' "$(echo "$STORM_CRED_X" | sed 's#/c/[^/]*/#/c/wrong/#')/echo" > wrong.out 2>/dev/null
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
        server = subprocess.Popen(
            [SERVER_BIN, "serve", "--vault-root", os.path.join(work, "vaults"), "--state", state,
             "--port", str(port)], stdout=open(server_log, "a"), stderr=subprocess.STDOUT)
        wait(lambda: call("GET", "/v1/health")[0] == 200, "the server")
        owner, _device, _ = storm_auth.sign_in(base, log_path=server_log)

        status, created = call("POST", "/v1/credentials", {
            "name": "X", "kind": "http", "scope": {"kind": "global"}, "value": TOKEN,
            "http": {"base_urls": [echo_base], "attach": {"type": "bearer"}}}, auth=owner)
        check("the owner stores the token bound to the echo server", status == 201, created)
        check("its view never holds the token", TOKEN not in json.dumps(created))

        _, issued = call("POST", "/v1/agent/hosts/enrollments", {"server_url": base}, auth=owner)
        enrolled = subprocess.run([RUNTIME_BIN, "enroll", "--state", host_state, "--name", "http-host"],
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
        check("the host advertises http credentials", "http" in (host["capabilities"].get("credentials") or []),
              host["capabilities"].get("credentials"))

        status, rec = call("POST", "/v1/agent/sessions", {
            "host_id": host_id, "workspace": "http", "provider": "shell",
            "terminal": {"cols": 80, "rows": 24}}, auth=owner)
        check("a session starts", status == 200, rec)
        sid = rec["id"]

        def read(name):
            try:
                return open(os.path.join(results, name)).read()
            except OSError:
                return None
        wait(lambda: read("wrong.out") is not None, "the session's requests")
        url = (read("url") or "").strip()
        check("the environment holds a loopback base URL, not the token",
              url.startswith("http://127.0.0.1:") and url.endswith("/X") and TOKEN not in url, url)
        check("curl succeeded", read("get.rc").strip() == "0" and read("post.rc").strip() == "0",
              (read("get.err"), read("post.err")))
        seen = Echo.seen
        check("the upstream saw the server's bearer, not the agent's",
              seen and seen[0]["authorization"] == f"Bearer {TOKEN}" and seen[0]["path"] == "/echo?a=1", seen)
        check("the upstream saw the posted body untouched", len(seen) > 1 and TOKEN in seen[1]["body"], seen)
        get_out, post_out = read("get.out"), read("post.out")
        check("the echo's answer reaches the session redacted",
              "redacted:X" in get_out and TOKEN not in get_out and "redacted:X" in post_out
              and TOKEN not in post_out, (get_out, post_out))
        check("a wrong token reaches nothing", read("wrong.out").strip() == "403" and len(seen) == 2,
              (read("wrong.out"), len(seen)))

        db = sqlite3.connect(f"file:{os.path.join(state, 'auth.db')}?mode=ro", uri=True)
        try:
            events = [(k, d) for k, d in db.execute(
                "SELECT kind, detail FROM security_events WHERE kind LIKE 'credential_%'")]
        finally:
            db.close()
        used = [json.loads(d) for k, d in events if k == "credential_used"]
        check("the use is audited once", len(used) == 1 and used[0]["session"] == sid
              and used[0]["name"] == "X", used)
        check("no event holds the token", all(TOKEN not in d for _, d in events))

        leaked = []
        for root in (host_state, workspaces):
            for r, _, fs in os.walk(root):
                for fn in fs:
                    p = os.path.join(r, fn)
                    if fn == "post.out" or fn == "runner.sh":
                        continue
                    try:
                        if not stat.S_ISSOCK(os.stat(p).st_mode) and TOKEN.encode() in open(p, "rb").read():
                            leaked.append(p)
                    except OSError:
                        pass
        for log in (server_log, runtime_log):
            if TOKEN in open(log, errors="replace").read():
                leaked.append(log)
        check("the token is in no host file, workspace output or log", not leaked, leaked)
        call("POST", f"/v1/agent/sessions/{sid}/end", {}, auth=owner)
    finally:
        echo.shutdown()
        for p in [runtime, server]:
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
