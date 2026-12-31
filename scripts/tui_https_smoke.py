#!/usr/bin/env python3
"""Loopback-only smoke for the native TUI over the HTTPS operator surface.

Drives the real TUI against an HTTPS shim that forwards each request into a real
cold `altitude serve once --json` invocation. The task is submitted by the TUI,
runs a real scripted HTTPS worker turn, is inspected and replied to in the TUI,
resumes on a second worker from its checkpoint, refuses the unavailable HTTPS
takeover without creating a local copy, and accepts the review. Responses are
dropped after commit to prove the TUI reuses durable delivery/reply ids and does
not duplicate a task, reply event or worker turn.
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
import sys
import tempfile
import threading
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
from tui import Tui  # noqa: E402

parser = argparse.ArgumentParser()
parser.add_argument("binary", type=Path)
ns = parser.parse_args()
binary = ns.binary.resolve(strict=True)

PROJECT_ID = "11111111-1111-4111-8111-111111111111"
INTENT = "Record a short summary of this workspace."
REPLY = "Looks good; carry on."

with tempfile.TemporaryDirectory(prefix="altitude-tui-https-smoke-") as directory:
    work = Path(directory)
    coordinator = work / "coordinator"
    client = work / "client"
    worker_home = work / "worker-home"
    home = work / "home"
    for path in (coordinator, client, worker_home, home):
        path.mkdir()
    cfg = coordinator / "serve.toml"
    host = ["serve", "--data-dir", str(coordinator), "--config", str(cfg)]

    env = {
        "PATH": os.environ.get("PATH", os.defpath),
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(home / "config"),
        "XDG_DATA_HOME": str(home / "data"),
        "TMPDIR": str(work),
        "NO_PROXY": "127.0.0.1",
        "no_proxy": "127.0.0.1",
        "ALTITUDE_SCRIPTED_AGENT": "1",
        "SSL_CERT_FILE": str(work / "root.pem"),
    }

    def invoke(args, payload=None, extra_env=None):
        return subprocess.run(
            [binary, *args], input=payload, capture_output=True, text=True,
            timeout=25, check=False, env={**env, **(extra_env or {})},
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

    coordinator_seed, coordinator_id = keypair("coordinator")
    write_identity(coordinator / "serve" / "identity.key", coordinator_seed)
    client_seed, operator_id = keypair("operator")
    write_identity(client / "data" / "identity.key", client_seed)
    operator_dir = coordinator / "serve" / "operators" / operator_id
    operator_dir.mkdir(parents=True)
    project = (
        f'[defaults]\nagent = "pi"\n'
        f'[[projects]]\nid = "{PROJECT_ID}"\nname = "demo"\nagent = "pi"\n'
    )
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
    dropped = {"submit": False, "reply": False, "accept": False}

    def once(request):
        proc = invoke([*host, "once", "--json"], json.dumps({"version": 1, "request": request}))
        try:
            return json.loads(proc.stdout)
        except Exception as error:
            raise RuntimeError(
                f"unreadable serve-once result: {error}: {proc.stderr[-400:]}"
            )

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
                route = {
                    "/operator/status": "operator_status",
                    "/operator/list": "operator_list",
                    "/operator/task": "operator_task",
                    "/operator/threads": "operator_threads",
                    "/operator/submit": "operator_submit",
                    "/operator/reply": "operator_reply",
                    "/operator/accept": "operator_accept",
                }.get(self.path)
                if self.path == "/worker":
                    auth = self.headers.get("Authorization", "")
                    if not auth.startswith("Bearer "):
                        self.send_error(400)
                        return
                    request = {"type": "worker", "grant": auth[7:], "request": body}
                    operations.append(("worker", body.get("action"), body.get("operation")))
                elif route is not None:
                    request = {"type": route, "proof": body}
                    payload = body.get("payload") if isinstance(body, dict) else None
                    durable = None
                    if isinstance(payload, dict):
                        durable = payload.get("delivery_id") or payload.get("reply_id")
                    operations.append((self.path, durable))
                else:
                    self.send_error(404)
                    return
                doc = once(request)
                if doc.get("status") == "unavailable":
                    text = json.dumps({"version": 1, "status": "unavailable"}).encode()
                    self.send_response(503)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(text)))
                    self.end_headers()
                    self.wfile.write(text)
                    return
                codes = {
                    "worker_challenge": 200, "worker_admitted": 200, "worker_refused": 403,
                    "worker_checkpoint": 200, "worker_turn_started": 200,
                    "worker_turn_declined": 200, "worker_recorded": 200,
                    "worker_turn_current": 200, "worker_probe": 200,
                    "worker_probe_idle": 200, "worker_probe_recorded": 200,
                    "worker_profile": 200, "worker_profile_absent": 200,
                    "task_status": 200, "task_list": 200, "thread_list": 200,
                    "task_submitted": 200, "task_replied": 200, "task_accepted": 200,
                    "not_found": 404, "input_refused": 403, "unavailable": 503,
                }
                # A post-commit response is lost once per durable write, so the TUI's
                # retry must reuse its id and the cold coordinator must replay it.
                kind = None
                if self.path == "/operator/submit":
                    kind = "submit"
                elif self.path == "/operator/reply":
                    kind = "reply"
                elif self.path == "/operator/accept":
                    kind = "accept"
                if (
                    kind
                    and not dropped[kind]
                    and doc.get("status") in {"task_submitted", "task_replied", "task_accepted"}
                ):
                    dropped[kind] = True
                    text = json.dumps({"version": 1, "status": "unavailable"}).encode()
                    self.send_response(503)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(text)))
                    self.end_headers()
                    self.wfile.write(text)
                    return
                text = json.dumps(doc).encode()
                self.send_response(codes.get(doc.get("status"), 500))
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(text)))
                self.end_headers()
                self.wfile.write(text)
            except (BrokenPipeError, ConnectionResetError, ssl.SSLError):
                pass
            except Exception as error:  # Record only the type: inputs carry proofs/grants.
                failures.append(type(error).__name__)
                try:
                    self.send_error(500)
                except OSError:
                    pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), Shim)
    tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    tls.minimum_version = ssl.TLSVersion.TLSv1_2
    tls.load_cert_chain(work / "server.pem", work / "server.key")
    server.socket = tls.wrap_socket(server.socket, server_side=True)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    port = server.server_address[1]
    origin = f"https://127.0.0.1:{port}"
    endpoint = f"{origin}#{coordinator_id}"

    provision = work / "provision.sh"
    provision.write_text(
        '#!/bin/sh\nset -eu\numask 077\n'
        'printf \'%s\\n\' "$ALTITUDE_WORKER_NAME" "$ALTITUDE_WORKER_TOKEN" '
        '"$ALTITUDE_MASTER_TICKET" > "$TMPDIR/ticket"\n'
    )
    provision.chmod(0o700)
    cfg.write_text(
        f'listen = "127.0.0.1:0"\n[store]\nkind = "sqlite"\n'
        f'[workers]\nmax = 1\nhttps_url = "{origin}/worker"\n'
        f'provision = "{provision}"\ndeprovision = "true"\n'
    )

    database = coordinator / "serve" / "altitude.db"
    client_config = work / "config.toml"
    client_config.write_text(
        f'remotes = ["{endpoint}"]\n'
        f'[defaults]\nagent = "pi"\n'
        f'[[projects]]\nid = "{PROJECT_ID}"\nname = "demo"\n'
        f'repository = "https://github.com/example/demo"\nagent = "pi"\n'
        f'host = "{endpoint}"\n'
        f'[projects.git_identity]\nname = "Fixture"\nemail = "fixture@example.com"\n'
    )
    git_config = client / "data" / "vcs" / "github" / "profile" / "git" / "config"
    git_config.parent.mkdir(parents=True)
    git_config.write_text(
        "[user]\n\tname = Fixture\n\temail = fixture@example.com\n"
        "[commit]\n\tgpgsign = false\n"
    )

    client_env = {
        **env,
        "ALTITUDE_CONFIG_DIR": str(client / "config"),
        "ALTITUDE_DATA_DIR": str(client / "data"),
        "ALTITUDE_CACHE_DIR": str(client / "cache"),
    }

    def history(task_id):
        with sqlite3.connect(database) as db:
            return [row[0] for row in db.execute(
                "select event_type from task_event_logs where task_id=? order by sequence", (task_id,))]

    def task_id_for_intent():
        with sqlite3.connect(database) as db:
            rows = db.execute(
                "select task_id, payload from task_event_logs where event_type='intent_expressed'"
            ).fetchall()
        found = [task for task, payload in rows if json.loads(payload)["data"]["intent"] == INTENT]
        return found

    def seed_review(task_id, thread_id, tag, capsule):
        with sqlite3.connect(database) as db:
            db.execute(
                "INSERT INTO task_event_logs (id, task_id, recorded_at_ms, payload) VALUES (?, ?, ?, ?)",
                (f"tui-seed-thread-{tag}", task_id, 0,
                 json.dumps({"type": "thread_opened", "data": {"thread": {
                     "id": thread_id, "kind": "ready_for_review", "title": "Ready for review",
                     "body": "Look at the work", "raised_at_ms": 0}}})),
            )
            db.execute(
                "INSERT INTO task_event_logs (id, task_id, recorded_at_ms, payload) VALUES (?, ?, ?, ?)",
                (f"tui-seed-pause-{tag}", task_id, 0,
                 json.dumps({"type": "execution_paused", "data": {
                     "execution_status": "paused", "has_sandbox": False,
                     "has_capsule": True, "execution_pause_reason": "awaiting_operator",
                     "capsule_path": capsule}})),
            )

    def capsule_path(task_id):
        with sqlite3.connect(database) as db:
            row = db.execute(
                "select payload from task_event_logs where task_id=? "
                "and event_type='capsule_saved' order by sequence desc limit 1",
                (task_id,),
            ).fetchone()
        assert row is not None, "the worker turn saved no capsule"
        return json.loads(row[0])["data"]["capsule_path"]

    def run_worker(root, label):
        worker_name, token, master = (work / "ticket").read_text().splitlines()
        assert master == f"{origin}/worker", master
        log = work / f"worker-{label}.log"
        handle = log.open("w")
        child = subprocess.Popen(
            [binary, "serve", "--data-dir", str(root), "worker", "--yes",
             "--name", worker_name, "--token", token, "--master", f"{origin}/worker"],
            stdin=subprocess.DEVNULL, stdout=handle, stderr=subprocess.STDOUT, text=True,
            env={**env, "HOME": str(worker_home),
                 "ALTITUDE_CONFIG_DIR": str(worker_config),
                 "ALTITUDE_CACHE_DIR": str(worker_cache)},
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

    tui_environment = {
        **client_env,
        "SSL_CERT_FILE": str(work / "root.pem"),
        "NO_PROXY": "127.0.0.1",
        "no_proxy": "127.0.0.1",
        "ALTITUDE_ISOLATION": "testbed",
        "HOME": str(home),
    }

    try:
        assert once({"type": "tick"}).get("status") == "idle"
        with Tui(binary, str(client), rows=44, cols=140, config=str(client_config),
                 environment=tui_environment) as tui:
            tui.wait_for("No tasks yet", timeout=25)
            time.sleep(1.5)
            tui.key("c")
            tui.wait_for("New task", timeout=10)
            tui.send(INTENT)
            tui.key("ctrl-enter")
            tui.wait_for("QUEUED", timeout=15)
            print("TUI submitted a task over HTTPS", flush=True)

            # Drop the response after commit on the first submit; the retry must
            # reuse the delivery id and find the one task created.
            tasks = task_id_for_intent()
            deadline = time.monotonic() + 10
            while time.monotonic() < deadline:
                submits = [entry[1] for entry in operations if entry[0] == "/operator/submit"]
                if len(submits) == 2:
                    break
                time.sleep(0.1)
            assert len(tasks) == 1, tasks
            task_id = tasks[0]
            submits = [entry[1] for entry in operations if entry[0] == "/operator/submit"]
            assert len(submits) == 2 and submits[0] == submits[1], submits
            assert history(task_id).count("intent_expressed") == 1, history(task_id)
            print("submit retry reused its delivery id and created one task", flush=True)

            # Turn one is a real scripted HTTPS worker run from a cold coordinator.
            dispatched = once({"type": "tick"})
            assert dispatched.get("status") == "dispatched", dispatched
            code, log = run_worker(work / "worker-one", "one")
            assert "HTTPS turn recorded" in log, f"turn one failed ({code}): {log[-800:]}"
            assert history(task_id).count("turn_started") == 1, history(task_id)
            capsule = capsule_path(task_id)
            seed_review(task_id, "t1", "1", capsule)
            tui.wait_for("Ready for review", timeout=15)
            print("TUI saw the review thread after a real worker turn", flush=True)

            # Taking over an HTTPS task is explicitly unavailable and creates no
            # local copy; the task stays owned by the coordinator.
            tui.key("ctrl-enter")
            tui.wait_for("Taking over an HTTPS task is unavailable", timeout=10)
            tui.key("enter")
            with sqlite3.connect(client / "data" / "altitude.db") as db:
                local_tasks = db.execute("select count(*) from tasks").fetchone()[0]
            assert local_tasks == 0, local_tasks
            assert history(task_id).count("transfer_staged") == 0, history(task_id)
            print("takeover refused clearly with no local copy or handover", flush=True)

            tui.key("enter")
            tui.wait_for("Look at the work", timeout=10)
            tui.key("ctrl-enter")
            tui.wait_for("shift-↩", timeout=10)
            before_reply = history(task_id)
            tui.send(REPLY)
            tui.key("enter")
            deadline = time.monotonic() + 15
            while time.monotonic() < deadline:
                names = history(task_id)
                if (
                    names.count("thread_message_posted") == before_reply.count("thread_message_posted") + 1
                    and names.count("execution_queued") == before_reply.count("execution_queued") + 1
                    and sum(1 for entry in operations if entry[0] == "/operator/reply") == 2
                ):
                    break
                time.sleep(0.2)
            names = history(task_id)
            assert names.count("thread_message_posted") == before_reply.count("thread_message_posted") + 1, names
            assert names.count("execution_queued") == before_reply.count("execution_queued") + 1, names
            replies = [entry[1] for entry in operations if entry[0] == "/operator/reply"]
            assert len(replies) == 2 and replies[0] == replies[1], replies
            with sqlite3.connect(database) as db:
                bodies = [json.loads(row[0])["data"]["body"] for row in db.execute(
                    "select payload from task_event_logs where task_id=? and event_type='thread_message_posted'",
                    (task_id,))]
            assert bodies.count(REPLY) == 1, bodies
            print("TUI reply retry landed once and queued one continuation", flush=True)

            # Turn two: a fresh real worker restores the checkpoint and runs once.
            dispatched = once({"type": "tick"})
            assert dispatched.get("status") == "dispatched", dispatched
            code, log = run_worker(work / "worker-two", "two")
            names = history(task_id)
            assert names.count("turn_started") == 2, names
            assert names.count("turn_ended") == 2, names
            assert names.count("capsule_saved") == 2, names
            assert "resumed=true" in log, "turn two did not restore the checkpoint:\n" + log[-1500:]
            assert any(len(entry) > 2 and entry[2] == "checkpoint" for entry in operations), operations
            print("one real worker continuation restored the checkpoint", flush=True)

            # Re-seed the operator pause on the same review thread, as the worker
            # would report, then accept through the TUI. The first acceptance
            # response is lost; the retry must still complete it once.
            seed_review(task_id, "t1", "2", capsule_path(task_id))
            tui.key("enter")
            tui.wait_for("Accept this work", timeout=10)
            tui.key("enter")
            tui.wait_for("Task completed", timeout=15)
            names = history(task_id)
            assert names.count("review_accepted") == 1, names
            assert names.count("task_completed") == 1, names
            accepts = [entry[1] for entry in operations if entry[0] == "/operator/accept"]
            assert len(accepts) == 2, accepts
            assert history(task_id).count("turn_started") == 2, history(task_id)
            print("TUI review acceptance completed the task once", flush=True)

        assert not failures, f"shim failures: {failures}"
        print(
            "PASS: TUI submit, list, review, reply, real worker continuation, clear "
            "takeover unavailability and accept worked over authenticated HTTPS",
            flush=True,
        )
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=3)
