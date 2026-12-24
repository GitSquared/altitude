"""Loopback-only HTTPS smoke for the operator reply that resumes a real worker.

A real `altitude remote reply` (authenticated operator surface) queues a task that
already holds a checkpoint, and a fresh real `altitude serve worker` fetches that
checkpoint under its own grant, restores it, and runs the second turn. No provider,
model, public listener or persistent state is used.
"""
import argparse
import base64
import http.server
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import sqlite3
import ssl
import subprocess
import tempfile
import threading
import time

parser = argparse.ArgumentParser()
parser.add_argument("binary", type=Path)
ns = parser.parse_args()
binary = ns.binary.resolve(strict=True)

with tempfile.TemporaryDirectory(prefix="altitude-resume-smoke-") as directory:
    work = Path(directory)
    coordinator = work / "coordinator"
    client = work / "client"
    worker_home = work / "worker-home"
    coordinator.mkdir()
    client.mkdir()
    worker_home.mkdir()
    cfg = coordinator / "serve.toml"
    cfg.write_text('listen = "127.0.0.1:0"\n[store]\nkind = "sqlite"\n')
    host = ["serve", "--data-dir", str(coordinator), "--config", str(cfg)]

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
        "ALTITUDE_SCRIPTED_AGENT": "1",
    }

    def invoke(args, payload=None, extra_env=None):
        return subprocess.run(
            [binary, *args], input=payload, capture_output=True, text=True,
            timeout=20, check=False, env={**env, **(extra_env or {})},
        )

    def openssl(*args):
        subprocess.run(["openssl", *args], cwd=work, check=True,
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=10)

    def keypair(name):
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

    def once(request):
        proc = invoke([*host, "once", "--json"], json.dumps({"version": 1, "request": request}))
        try:
            return json.loads(proc.stdout)
        except Exception as error:
            raise RuntimeError(f"unreadable serve-once result: {error}: {proc.stderr[-400:]}")

    coordinator_seed, coordinator_id = keypair("coordinator")
    write_identity(coordinator / "serve" / "identity.key", coordinator_seed)
    client_seed, operator_id = keypair("operator")
    write_identity(client / "data" / "identity.key", client_seed)
    operator_dir = coordinator / "serve" / "operators" / operator_id
    operator_dir.mkdir(parents=True)
    project = '[defaults]\nagent = "pi"\n[[projects]]\nid = "demo"\nname = "demo"\n'
    (operator_dir / "config.toml").write_text(project)

    openssl("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
            "-subj", "/CN=altitude test root",
            "-addext", "basicConstraints=critical,CA:TRUE",
            "-keyout", "root.key", "-out", "root.pem")
    openssl("req", "-new", "-newkey", "rsa:2048", "-nodes",
            "-subj", "/CN=127.0.0.1", "-keyout", "server.key", "-out", "server.csr")
    (work / "ext").write_text("subjectAltName=IP:127.0.0.1\nbasicConstraints=critical,CA:FALSE\n")
    openssl("x509", "-req", "-in", "server.csr", "-CA", "root.pem", "-CAkey", "root.key",
            "-CAcreateserial", "-out", "server.pem", "-days", "1", "-extfile", "ext")

    worker_config = work / "worker-config"
    worker_config.mkdir()
    (worker_config / "config.toml").write_text(project)
    worker_cache = work / "worker-cache"
    worker_cache.mkdir()

    failures = []
    operations = []

    class Shim(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_POST(self):
            self.connection.settimeout(25)
            try:
                length = int(self.headers.get("Content-Length", "0"))
                if not 1 <= length <= 7_000_000:
                    self.send_error(400)
                    return
                body = json.loads(self.rfile.read(length))
                if self.path == "/worker":
                    auth = self.headers.get("Authorization", "")
                    if not auth.startswith("Bearer "):
                        self.send_error(400)
                        return
                    request = {"type": "worker", "grant": auth[7:], "request": body}
                    operations.append((body.get("action"), body.get("operation")))
                elif self.path == "/operator/reply":
                    request = {"type": "operator_reply", "proof": body}
                elif self.path == "/operator/accept":
                    request = {"type": "operator_accept", "proof": body}
                elif self.path == "/operator/status":
                    request = {"type": "operator_status", "proof": body}
                elif self.path == "/operator/task":
                    request = {"type": "operator_task", "proof": body}
                elif self.path == "/operator/submit":
                    request = {"type": "operator_submit", "proof": body}
                else:
                    self.send_error(404)
                    return
                doc = once(request)
                codes = {
                    "worker_challenge": 200, "worker_admitted": 200, "worker_refused": 403,
                    "worker_checkpoint": 200, "worker_turn_started": 200,
                    "worker_turn_declined": 200, "worker_recorded": 200,
                    "worker_turn_current": 200, "worker_probe": 200,
                    "worker_probe_idle": 200, "worker_probe_recorded": 200,
                    "task_status": 200, "task_submitted": 200, "task_replied": 200,
                    "task_accepted": 200, "not_found": 404, "input_refused": 403,
                    "unavailable": 503,
                }
                text = json.dumps(doc).encode()
                self.send_response(codes.get(doc.get("status"), 500))
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(text)))
                self.end_headers()
                self.wfile.write(text)
            except Exception as error:  # Record only the type: inputs carry a grant.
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

    provision = work / "provision.sh"
    provision.write_text(
        '#!/bin/sh\nset -eu\numask 077\n'
        'printf \'%s\\n\' "$ALTITUDE_WORKER_NAME" "$ALTITUDE_WORKER_TOKEN" "$ALTITUDE_MASTER_TICKET" > "$TMPDIR/ticket"\n'
    )
    provision.chmod(0o700)
    cfg.write_text(
        f'listen = "127.0.0.1:0"\n[store]\nkind = "sqlite"\n'
        f'[workers]\nmax = 1\nhttps_url = "{endpoint}/worker"\n'
        f'provision = "{provision}"\ndeprovision = "true"\n'
    )

    client_env = {
        **env,
        "ALTITUDE_CONFIG_DIR": str(client / "config"),
        "ALTITUDE_DATA_DIR": str(client / "data"),
        "ALTITUDE_CACHE_DIR": str(client / "cache"),
        "SSL_CERT_FILE": str(work / "root.pem"),
    }
    database = coordinator / "serve" / "altitude.db"

    def remote(*args):
        return invoke(["remote", *args], extra_env=client_env)

    def remote_json(*args):
        result = remote(*args)
        assert result.returncode == 0, f"remote {args}: {result.stderr[-400:]}"
        return json.loads(result.stdout)

    def seed_pause(task_id, thread_id, tag, capsule):
        with sqlite3.connect(database) as db:
            db.execute(
                "INSERT INTO task_event_logs (id, task_id, recorded_at_ms, payload) VALUES (?, ?, ?, ?)",
                (f"seed-thread-{tag}", task_id, 0,
                 json.dumps({"type": "thread_opened", "data": {"thread": {
                     "id": thread_id, "kind": "ready_for_review", "title": "Ready",
                     "body": "Look", "raised_at_ms": 0}}})),
            )
            db.execute(
                "INSERT INTO task_event_logs (id, task_id, recorded_at_ms, payload) VALUES (?, ?, ?, ?)",
                (f"seed-pause-{tag}", task_id, 0,
                 json.dumps({"type": "execution_paused", "data": {
                     "execution_status": "paused", "has_sandbox": False,
                     "has_capsule": True, "execution_pause_reason": "awaiting_operator",
                     "capsule_path": capsule}})),
            )

    def capsule_path(task_id):
        with sqlite3.connect(database) as db:
            row = db.execute(
                "select payload from task_event_logs where task_id=? and event_type='capsule_saved' "
                "order by sequence desc limit 1", (task_id,)).fetchone()
        assert row is not None, "turn one saved no capsule"
        return json.loads(row[0])["data"]["capsule_path"]

    def run_worker(root, label):
        worker_name, token, master = (work / "ticket").read_text().splitlines()
        assert master == f"{endpoint}/worker", master
        log = work / f"worker-{label}.log"
        handle = log.open("w")
        child = subprocess.Popen(
            [binary, "serve", "--data-dir", str(root), "worker", "--yes", "--name", worker_name,
             "--token", token, "--master", f"{endpoint}/worker"],
            stdin=subprocess.DEVNULL, stdout=handle, stderr=subprocess.STDOUT, text=True,
            env={**env, "HOME": str(worker_home), "ALTITUDE_CONFIG_DIR": str(worker_config),
                 "ALTITUDE_CACHE_DIR": str(worker_cache), "SSL_CERT_FILE": str(work / "root.pem")},
        )
        deadline = time.monotonic() + 120
        while time.monotonic() < deadline:
            if child.poll() is not None:
                break
            if log.exists() and "HTTPS turn recorded" in log.read_text(errors="ignore"):
                break
            time.sleep(0.3)
        if child.poll() is None:
            child.terminate()
            try:
                child.wait(timeout=6)
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait()
        handle.close()
        text = log.read_text()
        assert token not in text
        return child.returncode, text

    def history(task_id):
        with sqlite3.connect(database) as db:
            return [row[0] for row in db.execute(
                "select event_type from task_event_logs where task_id=? order by sequence", (task_id,))]

    try:
        created = invoke([*host, "task", "create", "--operator", operator_id, "--project", "demo",
                          "--intent", "Read this workspace.", "--delivery-id", "resume:1"])
        assert created.returncode == 0, created.stderr[-400:]
        task_id = created.stdout.strip().split()[-1]

        # Turn one: a real scripted HTTPS worker runs and leaves a checkpoint.
        dispatched = once({"type": "tick"})
        assert dispatched == {"version": 1, "status": "dispatched", "task_id": task_id}, dispatched
        code, log = run_worker(work / "worker-one", "one")
        assert "HTTPS turn recorded" in log, f"turn one failed ({code}): {log[-800:]}"
        assert history(task_id).count("turn_started") == 1, history(task_id)
        assert history(task_id).count("capsule_saved") == 1, history(task_id)
        capsule = capsule_path(task_id)
        print("turn one recorded a checkpoint", flush=True)

        # The operator reply on the review thread, through the authenticated surface.
        seed_pause(task_id, "t1", "1", capsule)
        replied = remote_json("reply", "--endpoint", endpoint, "--coordinator", coordinator_id,
                              "--task-id", task_id, "--thread-id", "t1", "--body", "Carry on.",
                              "--reply-id", "resume-reply:1")
        assert replied["status"] == "task_replied" and replied["continuation"] == "queued", replied
        print("operator reply queued the continuation", flush=True)

        # Turn two: a fresh real worker fetches and restores the checkpoint.
        dispatched = once({"type": "tick"})
        assert dispatched == {"version": 1, "status": "dispatched", "task_id": task_id}, dispatched
        code, log = run_worker(work / "worker-two", "two")
        names = history(task_id)
        assert names.count("turn_started") == 2, names
        assert names.count("turn_ended") == 2, names
        assert names.count("capsule_saved") == 2, names
        assert "resumed=true" in log, "the second turn did not restore a checkpoint:\n" + log[-1500:]
        assert any(operation == "checkpoint" for _, operation in operations), operations
        print("turn two recorded its completion and restored the checkpoint", flush=True)

        # A turn that leaves the task queued; stage the operator pause a real worker
        # reports, then the repeated reply must add nothing and a tick must dispatch
        # nothing, while the accept still completes the review.
        seed_pause(task_id, "t2", "2", capsule_path(task_id))
        before = history(task_id)
        again = remote_json("reply", "--endpoint", endpoint, "--coordinator", coordinator_id,
                            "--task-id", task_id, "--thread-id", "t1", "--body", "Carry on.",
                            "--reply-id", "resume-reply:1")
        assert again == replied, (again, replied)
        after = history(task_id)
        assert after.count("execution_queued") == before.count("execution_queued"), (after, before)
        ticked = once({"type": "tick"})
        assert ticked.get("status") != "dispatched", ticked
        assert history(task_id).count("turn_started") == 2, history(task_id)
        print("repeated reply queued nothing and tick dispatched nothing", flush=True)

        # The terminal control operation.
        accepted = remote_json("accept", "--endpoint", endpoint, "--coordinator", coordinator_id,
                               "--task-id", task_id, "--thread-id", "t2")
        assert accepted["status"] == "task_accepted" and accepted["created"] is True, accepted
        after = remote_json("task", task_id, "--endpoint", endpoint, "--coordinator", coordinator_id)
        assert after["task"]["execution_status"] == "completed", after
        print("acceptance completed the review", flush=True)

        assert not failures, f"shim failures: {failures}"
        print("PASS: an operator reply resumed a real second HTTPS worker turn from its "
              "checkpoint, once, and the review was accepted", flush=True)
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=3)
