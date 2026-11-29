#!/usr/bin/env python3
"""`storm-runtime secret place --ssh`, end to end (decision 165-5).

A real storm-server, a real storm-runtime, and a session whose process runs
`storm-runtime secret place` toward two throwaway sshd instances on
127.0.0.1. The server holds the secret and the ssh key and writes the line
itself. What it proves:
- the file gets `VAR=value`, a backup of the old file is made with its mode,
  the other lines stay, and a second identical placement changes nothing;
- the session's output, the host's and the server's logs never hold the value;
- a host whose key the credential does not allow is refused before any login
  and nothing is written there; the refusal and the placements are audited.

Skipped when sshd or ssh-keygen is missing. The system sshd is never touched.

    SERVER_BIN=… RUNTIME_BIN=… python3 secret_place_e2e.py
"""

import base64
import glob
import http.client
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
import threading
import time
import urllib.error
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import storm_auth  # noqa: E402

SERVER_BIN = os.path.abspath(os.environ.get("SERVER_BIN", "target/debug/storm-server"))
RUNTIME_BIN = os.path.abspath(os.environ.get("RUNTIME_BIN", "../runtime/target/debug/storm-runtime"))
TESTDATA = os.path.join(HERE, "..", "testdata", "ssh")
CANARY = "CANARY-165-5-placed-value-$HOME-`x`-0123"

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


def wait(predicate, what, timeout=40):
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
    sshd, keygen = tool("sshd"), tool("ssh-keygen")
    if not (sshd and keygen):
        print("SKIP  sshd and ssh-keygen are needed")
        return

    port = free_port()
    base = f"http://127.0.0.1:{port}"
    work = tempfile.mkdtemp(prefix="storm-place-e2e-")
    state, host_state = os.path.join(work, "state"), os.path.join(work, "host")
    workspaces = os.path.join(work, "workspaces")
    dest = os.path.join(work, "dest")
    server_log, runtime_log = os.path.join(work, "server.log"), os.path.join(work, "runtime.log")
    os.makedirs(os.path.join(work, "vaults", "primary"))
    with open(os.path.join(work, "vaults", "primary", "Seed.md"), "w") as f:
        f.write("# Seed\n")
    os.makedirs(os.path.join(workspaces, "place"))
    os.makedirs(dest)
    results = os.path.join(workspaces, "place")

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

    sshds = {}
    user = subprocess.run(["id", "-un"], capture_output=True, text=True).stdout.strip()
    user_pub = open(os.path.join(TESTDATA, "ed.pub")).read().strip()
    key_pem = open(os.path.join(TESTDATA, "ed.key")).read()
    for name in ("good", "bad", "noauth", "cert"):
        d = os.path.join(work, f"sshd_{name}")
        os.makedirs(d)
        subprocess.run([keygen, "-q", "-t", "ed25519", "-N", "", "-f", os.path.join(d, "host_key")], check=True)
        pub = open(os.path.join(d, "host_key.pub")).read().strip()
        with open(os.path.join(d, "authorized_keys"), "w") as f:
            f.write("" if name == "noauth" else user_pub + "\n")
        extra = ""
        if name == "cert":
            subprocess.run([keygen, "-q", "-t", "ed25519", "-N", "", "-f", os.path.join(d, "ca")], check=True)
            subprocess.run([keygen, "-q", "-s", os.path.join(d, "ca"), "-I", "host", "-h", "-n", "127.0.0.1",
                            os.path.join(d, "host_key.pub")], check=True)
            extra = (f"HostCertificate {d}/host_key-cert.pub\n"
                     "HostKeyAlgorithms ssh-ed25519-cert-v01@openssh.com\n")
        p = free_port()
        with open(os.path.join(d, "sshd_config"), "w") as f:
            f.write(f"Port {p}\nListenAddress 127.0.0.1\nHostKey {d}/host_key\n{extra}"
                    f"AuthorizedKeysFile {d}/authorized_keys\nPidFile {d}/sshd.pid\n"
                    "UsePAM no\nPasswordAuthentication no\nStrictModes no\nLogLevel ERROR\n")
        sshds[name] = {"port": p, "pub": pub, "dir": d, "proc": None}
        with open(os.path.join(results, f"port_{name}"), "w") as f:
            f.write(str(p))

    app_env = os.path.join(dest, "app.env")
    bad_env = os.path.join(dest, "bad.env")
    warn_env = os.path.join(dest, "warn.env")
    with open(app_env, "wb") as f:
        f.write(b"# keep me\nKEEP=1\nAPP_VAR=old\nLATIN=caf\xe9\nexport APP_VAR=older\nOTHER=2\n")
    os.chmod(app_env, 0o640)
    with open(warn_env, "w") as f:
        f.write("X=1\n")
    os.chmod(warn_env, 0o644)

    runner = os.path.join(work, "runner.sh")
    with open(runner, "w") as f:
        f.write(f"""#!/bin/sh
cd "{results}"
run() {{
  "{RUNTIME_BIN}" secret place APP_SECRET --ssh "{user}@127.0.0.1:$2:$3" --as APP_VAR > "out_$1" 2>&1
  echo $? > "rc_$1"
  cat "out_$1"
}}
run good "$(cat port_good)" "{app_env}"
run again "$(cat port_good)" "{app_env}"
run bad "$(cat port_bad)" "{bad_env}"
run noauth "$(cat port_noauth)" "{bad_env}"
run cert "$(cat port_cert)" "{bad_env}"
run warn "$(cat port_good)" "{warn_env}"
echo done > done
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
            "name": "APP_SECRET", "kind": "secret", "scope": {"kind": "global"}, "value": CANARY}, auth=owner)
        check("the owner stores the secret", status == 201, created)
        status, created = call("POST", "/v1/credentials", {
            "name": "DEPLOY_KEY", "kind": "ssh", "scope": {"kind": "global"}, "value": key_pem,
            "ssh": {"allowed_hosts": [
                f"[127.0.0.1]:{sshds['good']['port']} {sshds['good']['pub']}",
                # The bad sshd presents its own key, which this line does not name.
                f"[127.0.0.1]:{sshds['bad']['port']} {sshds['good']['pub']}",
                f"[127.0.0.1]:{sshds['noauth']['port']} {sshds['noauth']['pub']}",
                f"[127.0.0.1]:{sshds['cert']['port']} {sshds['cert']['pub']}"]}}, auth=owner)
        check("and an ssh key allowed to those hosts", status == 201, created)

        _, issued = call("POST", "/v1/agent/hosts/enrollments", {"server_url": base}, auth=owner)
        enrolled = subprocess.run([RUNTIME_BIN, "enroll", "--state", host_state, "--name", "place-host"],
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
        wait(host_online, "the host")

        status, rec = call("POST", "/v1/agent/sessions", {
            "host_id": host_id, "workspace": "place", "provider": "shell",
            "terminal": {"cols": 120, "rows": 24}}, auth=owner)
        check("a session starts", status == 200, rec)
        sid = rec["id"]

        collected = []

        def tail():
            try:
                conn = http.client.HTTPConnection("127.0.0.1", port, timeout=60)
                conn.request("GET", f"/v1/agent/sessions/{sid}/terminal/stream?offset=0",
                             headers={"authorization": owner})
                resp = conn.getresponse()
                event = None
                for raw in resp:
                    line = raw.decode(errors="replace").rstrip("\n")
                    if line.startswith("event:"):
                        event = line[6:].strip()
                    elif line.startswith("data:") and event == "output":
                        collected.append(base64.b64decode(line[5:].strip()).decode(errors="replace"))
            except Exception:
                pass
        threading.Thread(target=tail, daemon=True).start()

        def read(name):
            try:
                return open(os.path.join(results, name)).read()
            except OSError:
                return None
        wait(lambda: read("done") is not None, "the three placements")
        time.sleep(1)

        out_good, out_again, out_bad = read("out_good"), read("out_again"), read("out_bad")
        check("the placement succeeds", read("rc_good").strip() == "0", out_good)
        check("it says where and names the backup",
              out_good.startswith("placed APP_SECRET as APP_VAR in 127.0.0.1:") and "(backup: " in out_good, out_good)
        raw = open(app_env, "rb").read()
        content = raw.decode("latin-1")
        lines = content.splitlines()
        check("the file has the line, once, as written", lines.count(f"APP_VAR={CANARY}") == 1
              and sum(1 for l in lines if "APP_VAR=" in l) == 1, content)
        check("the other lines are untouched, a Latin-1 one included", {"# keep me", "KEEP=1", "OTHER=2"} <= set(lines)
              and b"LATIN=caf\xe9\n" in raw, content)
        check("the first VAR line is replaced in place", lines.index(f"APP_VAR={CANARY}") == 2, lines)
        check("the file keeps its mode", stat.S_IMODE(os.stat(app_env).st_mode) == 0o640)
        baks = glob.glob(app_env + ".storm-bak-*")
        check("one backup holds the old file, with its mode",
              len(baks) == 1 and open(baks[0], "rb").read().startswith(b"# keep me\nKEEP=1\nAPP_VAR=old\n")
              and stat.S_IMODE(os.stat(baks[0]).st_mode) == 0o640, baks)
        check("a second identical placement is unchanged, with no new backup",
              read("rc_again").strip() == "0" and out_again.startswith("unchanged APP_SECRET")
              and len(glob.glob(app_env + ".storm-bak-*")) == 1, (out_again, glob.glob(app_env + '.storm-bak-*')))
        check("a host key the credential does not allow is refused",
              read("rc_bad").strip() != "0" and "host_key_not_allowed" in out_bad, out_bad)
        out_noauth, out_cert, out_warn = read("out_noauth"), read("out_cert"), read("out_warn")
        check("a host that rejects the key is auth_failed", "auth_failed" in out_noauth, out_noauth)
        check("a host that offers only a certificate is refused, not trusted",
              read("rc_cert").strip() != "0" and ("host_key_not_allowed" in out_cert), out_cert)
        check("an existing file readable by others is placed, with a warning",
              read("rc_warn").strip() == "0" and "warning: file is readable by group/others (mode 644)" in out_warn
              and "X=1" in open(warn_env).read(), out_warn)
        check("and nothing is written there", not os.path.exists(bad_env)
              and not [n for n in os.listdir(dest) if n.startswith(".storm-")], os.listdir(dest))
        check("no temp file is left behind", not [n for n in os.listdir(dest) if n.startswith(".storm-")])

        db = sqlite3.connect(f"file:{os.path.join(state, 'auth.db')}?mode=ro", uri=True)
        try:
            events = [(k, d) for k, d in db.execute(
                "SELECT kind, detail FROM security_events WHERE kind LIKE 'credential_%'")]
        finally:
            db.close()
        placed = [json.loads(d) for k, d in events if k == "credential_placed"]
        refused = [json.loads(d) for k, d in events if k == "credential_refused"]
        check("both placements are audited with the destination and the key used",
              len(placed) == 3 and all(p["via"] == "DEPLOY_KEY" and p["var"] == "APP_VAR"
                                       and p["destination"].split(":")[-1] in (app_env, warn_env) and p["outcome"] in ("placed", "unchanged")
                                       for p in placed), placed)
        check("the refusal is audited", any(r.get("reason") == "host_key_not_allowed" for r in refused), refused)
        check("no audit row holds the value", not any("CANARY-165-5" in d for _, d in events))

        text = "".join(collected)
        leaked = []
        for label, blob in (("session output", text), ("out files", (out_good or "") + out_again + out_bad + out_noauth + out_cert)):
            if "CANARY-165-5" in blob:
                leaked.append(label)
        for log in (server_log, runtime_log):
            if "CANARY-165-5" in open(log, errors="replace").read():
                leaked.append(log)
        for root in (host_state,):
            for r, _, fs in os.walk(root):
                for fn in fs:
                    p = os.path.join(r, fn)
                    try:
                        if not stat.S_ISSOCK(os.stat(p).st_mode) and b"CANARY-165-5" in open(p, "rb").read():
                            leaked.append(p)
                    except OSError:
                        pass
        check("the value is in no session output, host file or log", not leaked and "placed APP_SECRET" in text, leaked)
        call("POST", f"/v1/agent/sessions/{sid}/end", {}, auth=owner)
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
