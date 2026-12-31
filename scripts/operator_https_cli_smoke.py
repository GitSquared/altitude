"""Loopback-only HTTPS smoke for the native operator surface.

Run a real `altitude remote` client against a TLS endpoint that forwards into real
`altitude serve once --json` processes. This creates no public listener, contacts no
provider and uses a temporary SQLite database. It proves submit, owner-scoped status
(including the thread the operator must answer), an authorized reply that resumes the
task, replay safety, and refusals for wrong credentials and wrong roles.
"""
import argparse
import base64
import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import sqlite3
import ssl
import subprocess
import tempfile
import threading

parser = argparse.ArgumentParser()
parser.add_argument("binary", type=Path)
parser.add_argument("--require-transport-header", action="store_true", help="Also exercise private HTTPS gateway authentication.")
ns = parser.parse_args()
binary = ns.binary.resolve(strict=True)

with tempfile.TemporaryDirectory(prefix="altitude-operator-smoke-") as directory:
    work = Path(directory)
    coordinator = work / "coordinator"
    client = work / "client"
    coordinator.mkdir()
    client.mkdir()
    cfg = coordinator / "serve.toml"
    cfg.write_text('listen = "127.0.0.1:0"\n[store]\nkind = "sqlite"\n')

    # The operator client's isolated home: it must not load a developer's database,
    # credentials or installation identity.
    home = work / "home"
    home.mkdir()
    env = {
        "PATH": os.environ.get("PATH", os.defpath),
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(home / "config"),
        "XDG_DATA_HOME": str(home / "data"),
        "TMPDIR": str(work),
        "NO_PROXY": "127.0.0.1",
        "no_proxy": "127.0.0.1",
    }
    client_env = {
        **env,
        "ALTITUDE_CONFIG_DIR": str(client / "config"),
        "ALTITUDE_DATA_DIR": str(client / "data"),
        "ALTITUDE_CACHE_DIR": str(client / "cache"),
    }

    def invoke(args, payload=None, extra_env=None):
        return subprocess.run(
            [binary, *args],
            input=payload,
            capture_output=True,
            text=True,
            timeout=15,
            check=False,
            env={**env, **(extra_env or {})},
        )

    def openssl(*args):
        subprocess.run(
            ["openssl", *args],
            cwd=work,
            check=True,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=10,
        )

    def keypair(name):
        """An Ed25519 seed and its public key, as the native client reads them."""
        openssl("genpkey", "-algorithm", "ED25519", "-out", f"{name}.pem")
        openssl("pkey", "-in", f"{name}.pem", "-outform", "DER", "-out", f"{name}.key")
        openssl("pkey", "-in", f"{name}.pem", "-pubout", "-outform", "DER", "-out", f"{name}.pub")
        seed = (work / f"{name}.key").read_bytes()[-32:]
        public = (work / f"{name}.pub").read_bytes()[-32:]
        return base64.b64encode(seed).decode(), public.hex()

    def write_identity(path, seed):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(seed + "\n")
        path.chmod(0o600)

    # The coordinator's installation key is the audience every operator proof is
    # addressed to; the client holds its own key, which names the operator.
    coordinator_seed, coordinator_id = keypair("coordinator")
    write_identity(coordinator / "serve" / "identity.key", coordinator_seed)
    client_seed, operator_id = keypair("operator")
    write_identity(client / "data" / "identity.key", client_seed)

    # The operator's own settings on this machine are what say their project exists.
    operator_dir = coordinator / "serve" / "operators" / operator_id
    operator_dir.mkdir(parents=True)
    (operator_dir / "config.toml").write_text(
        '[defaults]\nagent = "pi"\n[[projects]]\nid = "demo"\nname = "demo"\n'
    )

    openssl(
        "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
        "-subj", "/CN=altitude test root",
        "-addext", "basicConstraints=critical,CA:TRUE",
        "-keyout", "root.key", "-out", "root.pem",
    )
    openssl(
        "req", "-new", "-newkey", "rsa:2048", "-nodes",
        "-subj", "/CN=127.0.0.1", "-keyout", "server.key", "-out", "server.csr",
    )
    (work / "ext").write_text(
        "subjectAltName=IP:127.0.0.1\nbasicConstraints=critical,CA:FALSE\n"
    )
    openssl(
        "x509", "-req", "-in", "server.csr", "-CA", "root.pem", "-CAkey", "root.key",
        "-CAcreateserial", "-out", "server.pem", "-days", "1", "-extfile", "ext",
    )

    failures = []

    def once(request):
        proc = invoke(["serve", "--data-dir", str(coordinator), "--config", str(cfg),
                       "once", "--json"], json.dumps({"version": 1, "request": request}))
        try:
            return json.loads(proc.stdout)
        except Exception as error:
            raise RuntimeError(f"unreadable serve-once result: {error}: {proc.stderr[-400:]}")

    class Shim(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_POST(self):
            self.connection.settimeout(20)
            if ns.require_transport_header and self.headers.get("X-Test-Transport") != "fixture-auth:123":
                self.send_error(401)
                return
            route = {"/operator/status": "operator_status",
                     "/operator/list": "operator_list",
                     "/operator/task": "operator_task",
                     "/operator/threads": "operator_threads",
                     "/operator/submit": "operator_submit",
                     "/operator/reply": "operator_reply",
                     "/operator/accept": "operator_accept"}.get(self.path)
            if route is None:
                self.send_error(404)
                return
            try:
                length = int(self.headers.get("Content-Length", "0"))
                if not 1 <= length <= 262144:
                    self.send_error(400)
                    return
                proof = json.loads(self.rfile.read(length))
                doc = once({"type": route, "proof": proof})
                codes = {
                    "task_status": 200, "task_list": 200, "thread_list": 200,
                    "task_submitted": 200, "task_replied": 200, "task_accepted": 200,
                    "not_found": 404, "input_refused": 403, "unavailable": 503,
                }
                status = codes.get(doc.get("status"), 500)
                text = json.dumps(doc).encode()
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(text)))
                self.end_headers()
                self.wfile.write(text)
            except Exception as error:  # Record only the type: inputs carry a proof.
                failures.append(type(error).__name__)
                self.send_error(500)

    server = ThreadingHTTPServer(("127.0.0.1", 0), Shim)
    tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    tls.minimum_version = ssl.TLSVersion.TLSv1_2
    tls.load_cert_chain(work / "server.pem", work / "server.key")
    server.socket = tls.wrap_socket(server.socket, server_side=True)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    port = server.server_address[1]
    endpoint = f"https://127.0.0.1:{port}"
    client_env = {**client_env, "SSL_CERT_FILE": str(work / "root.pem")}

    def remote_call(*args):
        return invoke(["remote", *args], extra_env=client_env)

    def remote_json(*args):
        result = remote_call(*args)
        assert result.returncode == 0, f"remote {args}: {result.stderr[-400:]}"
        return json.loads(result.stdout)

    try:
        if ns.require_transport_header:
            args = ("submit", "--endpoint", endpoint, "--coordinator", coordinator_id,
                    "--project", "demo", "--intent", "Must not be admitted.",
                    "--delivery-id", "transport:refused")
            assert remote_call(*args).returncode != 0, "missing gateway credential accepted"
            assert invoke(["remote", *args], extra_env={**client_env, "ALTITUDE_REMOTE_HEADER": "X-Test-Transport: wrong"}).returncode != 0, "wrong gateway credential accepted"
            client_env["ALTITUDE_REMOTE_HEADER"] = "X-Test-Transport: fixture-auth:123"
            print("private gateway rejects missing/wrong header; testing native signed calls behind it", flush=True)
        submit = remote_json(
            "submit", "--endpoint", endpoint, "--coordinator", coordinator_id,
            "--project", "demo", "--intent", "Record a short summary of this workspace.",
            "--delivery-id", "operator:1",
        )
        assert submit["status"] == "task_submitted" and submit["created"] is True, submit
        task_id = submit["task_id"]
        print("submitted", task_id, flush=True)

        # A replay under the same id and request is the same task, not a second one.
        replay = remote_json(
            "submit", "--endpoint", endpoint, "--coordinator", coordinator_id,
            "--project", "demo", "--intent", "Record a short summary of this workspace.",
            "--delivery-id", "operator:1",
        )
        assert replay["task_id"] == task_id and replay["created"] is False, replay
        print("submit replay returned the same task", flush=True)

        # The task reaches its operator pause exactly as the worker turn records one:
        # an open review thread and a paused run. This stands in for the real agent,
        # which cannot run without a harness; it proves the operator surface's own
        # resume and acceptance writes, not that a worker ran.
        database = coordinator / "serve" / "altitude.db"

        def seed_review(task_id, thread_id, tag):
            with sqlite3.connect(database) as db:
                db.execute(
                    "INSERT INTO task_event_logs (id, task_id, recorded_at_ms, payload) VALUES (?, ?, ?, ?)",
                    (f"smoke-thread-{tag}", task_id, 0,
                     json.dumps({"type": "thread_opened", "data": {"thread": {
                         "id": thread_id, "kind": "ready_for_review",
                         "title": "Ready for review", "body": "Look at the work",
                         "raised_at_ms": 0}}})),
                )
                db.execute(
                    "INSERT INTO task_event_logs (id, task_id, recorded_at_ms, payload) VALUES (?, ?, ?, ?)",
                    (f"smoke-pause-{tag}", task_id, 0,
                     json.dumps({"type": "execution_paused", "data": {
                         "execution_status": "paused", "has_sandbox": False,
                         "has_capsule": True, "execution_pause_reason": "awaiting_operator",
                         "capsule_path": ""}})),
                )

        seed_review(task_id, "t1", "1")

        # The v1 status route is untouched: it answers the old shape with no thread.
        legacy = remote_json(
            "status", task_id, "--endpoint", endpoint, "--coordinator", coordinator_id
        )
        assert legacy["status"] == "task_status", legacy
        assert legacy["task"]["execution_status"] == "paused", legacy
        assert "thread_id" not in legacy["task"], legacy
        print("v1 status kept its old response shape", flush=True)

        listed = remote_json("list", "--endpoint", endpoint, "--coordinator", coordinator_id)
        assert listed["status"] == "task_list", listed
        assert [entry["id"] for entry in listed["tasks"]] == [task_id], listed
        threads = remote_json(
            "threads", task_id, "--endpoint", endpoint, "--coordinator", coordinator_id
        )
        assert threads["status"] == "thread_list" and threads["task_id"] == task_id, threads
        assert threads["threads"][0]["id"] == "t1", threads
        print("list and threads returned the owner's task and review", flush=True)

        task = remote_json(
            "task", task_id, "--endpoint", endpoint, "--coordinator", coordinator_id
        )
        assert task["status"] == "task_status", task
        facts = task["task"]
        assert facts["pause_reason"] == "awaiting_operator", facts
        assert facts["thread_id"] == "t1" and facts["thread_kind"] == "ready_for_review", facts
        print("task read named the review thread", facts["thread_id"], flush=True)

        reply_args = (
            "reply", "--endpoint", endpoint, "--coordinator", coordinator_id,
            "--task-id", task_id, "--thread-id", "t1", "--body", "Looks good; carry on.",
            "--reply-id", "operator-reply:1",
        )
        replied = remote_json(*reply_args)
        assert replied["status"] == "task_replied", replied
        assert replied["reply_id"] == "operator-reply:1", replied
        # A stopped task is resumed by the reply, exactly once.
        assert replied["continuation"] == "queued", replied
        print("reply resumed the task once", flush=True)

        # The same reply id and body lands once; a changed body under it is refused.
        again = remote_json(*reply_args)
        assert again == replied, (again, replied)
        changed = remote_call(
            "reply", "--endpoint", endpoint, "--coordinator", coordinator_id,
            "--task-id", task_id, "--thread-id", "t1", "--body", "Something else.",
            "--reply-id", "operator-reply:1",
        )
        assert changed.returncode != 0, "a changed body under the same reply id was accepted"
        print("reply replay landed once; a changed body was refused", flush=True)

        # The terminal control operation: accept a review, once, idempotently.
        second = remote_json(
            "submit", "--endpoint", endpoint, "--coordinator", coordinator_id,
            "--project", "demo", "--intent", "Review me.", "--delivery-id", "operator:2",
        )
        seed_review(second["task_id"], "t2", "2")
        accept_args = (
            "accept", "--endpoint", endpoint, "--coordinator", coordinator_id,
            "--task-id", second["task_id"], "--thread-id", "t2",
        )
        accepted = remote_json(*accept_args)
        assert accepted["status"] == "task_accepted" and accepted["created"] is True, accepted
        replay_accept = remote_json(*accept_args)
        assert replay_accept["created"] is False, replay_accept
        after = remote_json(
            "task", second["task_id"], "--endpoint", endpoint, "--coordinator", coordinator_id
        )
        assert after["task"]["execution_status"] == "completed", after
        print("acceptance completed the review once", flush=True)

        # Another coordinator's audience, and another operator, are refused.
        wrong_audience = remote_call(
            "task", task_id, "--endpoint", endpoint,
            "--coordinator", "0" * 64,
        )
        assert wrong_audience.returncode != 0, "a wrong audience was accepted"
        print("wrong audience refused", flush=True)

        stranger_seed, _ = keypair("stranger")
        write_identity(client / "stranger" / "identity.key", stranger_seed)
        stranger_env = {
            **client_env,
            "ALTITUDE_DATA_DIR": str(client / "stranger"),
        }
        stranger = invoke(
            ["remote", "task", task_id, "--endpoint", endpoint,
             "--coordinator", coordinator_id],
            extra_env=stranger_env,
        )
        assert stranger.returncode == 0, stranger.stderr[-400:]
        assert json.loads(stranger.stdout)["status"] == "not_found", stranger.stdout
        # The foreign and the absent task answer the same `not_found`.
        absent = invoke(
            ["remote", "task", "task-absent", "--endpoint", endpoint,
             "--coordinator", coordinator_id],
            extra_env=stranger_env,
        )
        assert json.loads(absent.stdout)["status"] == "not_found", absent.stdout
        stranger_submit = invoke(
            ["remote", "submit", "--endpoint", endpoint, "--coordinator", coordinator_id,
             "--project", "demo", "--intent", "do the thing",
             "--delivery-id", "operator:3"],
            extra_env=stranger_env,
        )
        assert stranger_submit.returncode != 0, "a foreign project was accepted"
        print("another operator's proof sees neither the tasks nor the project", flush=True)
        print(
            "PASS: native client over TLS submitted, read the review thread, resumed once, "
            "accepted once and refused wrong credentials",
            flush=True,
        )
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=3)
        assert not failures, f"shim failures: {failures}"
