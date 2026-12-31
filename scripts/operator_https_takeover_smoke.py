"""Loopback-only HTTPS smoke for safe operator takeover of paused portable tasks.

A real local object-store fixture receives a worker's out-of-band checkpoint. A
real `altitude remote takeover` (and the native TUI) authenticates to cold
`serve once --json` invocations, receives only a signed download capability and
the task record, fetches the checkpoint directly from the store, lands it in the
local task store, and confirms the fenced handoff. The TUI then restores the
checkpoint into a local sandbox under operator control. No provider, public
listener, cloud service or model is used.
"""
import argparse
import base64
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import sqlite3
import ssl
import stat
import subprocess
import sys
import tempfile
import threading
import time
from urllib.parse import urlparse, parse_qs

sys.path.insert(0, str(Path(__file__).resolve().parent))
from tui import Tui  # noqa: E402

parser = argparse.ArgumentParser()
parser.add_argument("binary", type=Path)
ns = parser.parse_args()
binary = ns.binary.resolve(strict=True)

MARKER = "TAKEOVER_CHECKPOINT_MARKER_7f3a"
S3_ACCESS_KEY = "AKIAFIXTUREACCESS"
S3_SECRET_KEY = "fixture-s3-secret-canary-not-in-any-output"
GATEWAY_SECRET = "gateway-canary-secret-not-for-the-store"
PROJECT_ID = "11111111-1111-4111-8111-111111111111"

with tempfile.TemporaryDirectory(prefix="altitude-https-takeover-smoke-") as directory:
    work = Path(directory)
    coordinator = work / "coordinator"
    cli_client = work / "cli-client"
    tui_client = work / "tui-client"
    wrong_client = work / "wrong-client"
    machine2_client = work / "machine2-client"
    tui_recovery_client = work / "tui2"
    tui_removed_client = work / "tui3"
    worker_home = work / "worker-home"
    home = work / "home"
    for path in (
        coordinator, cli_client, tui_client, wrong_client, machine2_client,
        tui_recovery_client, tui_removed_client, worker_home, home,
    ):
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
    coordinator_env = {
        **env,
        "FIXTURE_S3_ACCESS_KEY": S3_ACCESS_KEY,
        "FIXTURE_S3_SECRET_KEY": S3_SECRET_KEY,
    }

    def invoke(args, payload=None, extra_env=None, wait=30):
        return subprocess.run(
            [binary, *args], input=payload, capture_output=True, text=True,
            timeout=wait, check=False, env={**env, **(extra_env or {})},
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
    operator_seed, operator_id = keypair("operator")
    write_identity(cli_client / "data" / "identity.key", operator_seed)
    write_identity(tui_client / "data" / "identity.key", operator_seed)
    write_identity(machine2_client / "data" / "identity.key", operator_seed)
    write_identity(tui_recovery_client / "data" / "identity.key", operator_seed)
    write_identity(tui_removed_client / "data" / "identity.key", operator_seed)
    wrong_seed, wrong_id = keypair("wrong-operator")
    write_identity(wrong_client / "data" / "identity.key", wrong_seed)

    operator_dir = coordinator / "serve" / "operators" / operator_id
    operator_dir.mkdir(parents=True)
    project_toml = (
        '[defaults]\nagent = "pi"\n'
        '[[projects]]\n'
        f'id = "{PROJECT_ID}"\nname = "demo"\nagent = "pi"\n'
        f'setup_command = "printf TAKEOVER_%s_MARKER_7f3a CHECKPOINT > /tmp/takeover-proof.txt"\n'
    )
    (operator_dir / "config.toml").write_text(project_toml)
    worker_config = work / "worker-config"
    worker_config.mkdir()
    (worker_config / "config.toml").write_text(project_toml)
    worker_cache = work / "worker-cache"
    worker_cache.mkdir()

    openssl("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
            "-subj", "/CN=altitude test root",
            "-addext", "basicConstraints=critical,CA:TRUE",
            "-keyout", "root.key", "-out", "root.pem")
    openssl("req", "-new", "-newkey", "rsa:2048", "-nodes",
            "-subj", "/CN=127.0.0.1", "-keyout", "server.key", "-out", "server.csr")
    (work / "ext").write_text("subjectAltName=IP:127.0.0.1\nbasicConstraints=critical,CA:FALSE\n")
    openssl("x509", "-req", "-in", "server.csr", "-CA", "root.pem", "-CAkey", "root.key",
            "-CAcreateserial", "-out", "server.pem", "-days", "1", "-extfile", "ext")

    store_objects = {}
    store_requests = []
    store_failures = []
    store_unavailable = {"on": False}

    class StoreFixture(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def _path(self):
            return urlparse(self.path).path

        def _record(self, method):
            store_requests.append((method, self.path, dict(self.headers)))

        def do_PUT(self):
            self._record("PUT")
            try:
                length = int(self.headers.get("Content-Length", "0"))
                body = self.rfile.read(length)
                checksum = base64.b64encode(hashlib.sha256(body).digest()).decode()
                claimed = self.headers.get("x-amz-checksum-sha256")
                if claimed is not None and claimed != checksum:
                    self.send_error(400)
                    return
                path = self._path()
                if self.headers.get("If-None-Match") == "*" and path in store_objects:
                    self.send_error(412)
                    return
                store_objects[path] = (body, checksum)
                self.send_response(200)
                self.send_header("x-amz-checksum-sha256", checksum)
                self.send_header("Content-Length", "0")
                self.end_headers()
            except Exception as error:
                store_failures.append(type(error).__name__)
                try:
                    self.send_error(500)
                except OSError:
                    pass

        def do_HEAD(self):
            self._record("HEAD")
            if store_unavailable["on"]:
                self.send_error(503)
                return
            path = self._path()
            if path not in store_objects:
                self.send_error(404)
                return
            body, checksum = store_objects[path]
            self.send_response(200)
            self.send_header("Content-Length", str(len(body)))
            self.send_header("x-amz-checksum-sha256", checksum)
            self.end_headers()

        def do_GET(self):
            self._record("GET")
            path = self._path()
            if path not in store_objects:
                self.send_error(404)
                return
            body, _ = store_objects[path]
            self.send_response(200)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    store = ThreadingHTTPServer(("127.0.0.1", 0), StoreFixture)
    store_thread = threading.Thread(target=store.serve_forever, daemon=True)
    store_thread.start()
    store_port = store.server_address[1]
    store_origin = f"http://127.0.0.1:{store_port}"

    failures = []
    operations = []
    dropped = {}
    outage = {}
    lose_stage_then_unavailable = set()
    takeover_responses = []

    def once(request):
        proc = invoke([*host, "once", "--json"], json.dumps({"version": 1, "request": request}),
                      extra_env=coordinator_env, wait=30)
        try:
            return json.loads(proc.stdout)
        except Exception as error:
            raise RuntimeError(
                f"unreadable serve-once result: {error}: {proc.stderr[-400:]}"
            )

    operator_routes = {
        "/operator/status": "operator_status",
        "/operator/list": "operator_list",
        "/operator/task": "operator_task",
        "/operator/threads": "operator_threads",
        "/operator/submit": "operator_submit",
        "/operator/reply": "operator_reply",
        "/operator/accept": "operator_accept",
        "/operator/takeover": "operator_takeover",
        "/operator/takeover_confirm": "operator_takeover_confirm",
    }

    class Shim(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_POST(self):
            self.connection.settimeout(30)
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
                elif self.path in operator_routes:
                    request = {"type": operator_routes[self.path], "proof": body}
                else:
                    self.send_error(404)
                    return
                doc = once(request)
                payload = body.get("payload") if isinstance(body, dict) else None
                durable = payload.get("transfer_id") if isinstance(payload, dict) else None
                requested_task = payload.get("task_id") if isinstance(payload, dict) else None
                if durable is None and isinstance(payload, dict):
                    durable = payload.get("delivery_id")
                operations.append((self.path, durable, doc.get("status"), doc.get("created"),
                                   requested_task))
                if self.path == "/operator/takeover" and doc.get("status") == "task_takeover":
                    text = json.dumps(doc).encode()
                    takeover_responses.append((payload.get("task_id"), text))
                if (
                    self.path == "/operator/takeover"
                    and doc.get("status") == "task_takeover"
                    and requested_task in lose_stage_then_unavailable
                ):
                    lose_stage_then_unavailable.remove(requested_task)
                    store_unavailable["on"] = True
                    text = json.dumps({"version": 1, "status": "unavailable"}).encode()
                    self.send_response(503)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(text)))
                    self.end_headers()
                    self.wfile.write(text)
                    return
                drop_this = (
                    self.path in ("/operator/takeover", "/operator/takeover_confirm")
                    and doc.get("status") in {"task_takeover", "takeover_committed"}
                    and (
                        outage.get(self.path)
                        or (not outage.get(self.path) and not dropped.get(self.path))
                    )
                )
                if drop_this:
                    if not outage.get(self.path):
                        dropped[self.path] = True
                    text = json.dumps({"version": 1, "status": "unavailable"}).encode()
                    self.send_response(503)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(text)))
                    self.end_headers()
                    self.wfile.write(text)
                    return
                codes = {
                    "task_takeover": 200, "takeover_committed": 200,
                    "task_status": 200, "task_list": 200, "thread_list": 200,
                    "task_submitted": 200, "task_replied": 200, "task_accepted": 200,
                    "not_found": 404, "input_refused": 403, "unavailable": 503,
                    "worker_challenge": 200, "worker_admitted": 200, "worker_refused": 403,
                    "worker_checkpoint": 200, "worker_transfer": 200, "worker_turn_started": 200,
                    "worker_turn_declined": 200, "worker_recorded": 200,
                    "worker_turn_current": 200, "worker_probe": 200,
                    "worker_probe_idle": 200, "worker_probe_recorded": 200,
                    "worker_profile": 200, "worker_profile_absent": 200,
                }
                text = json.dumps(doc).encode()
                self.send_response(codes.get(doc.get("status"), 500))
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(text)))
                self.end_headers()
                self.wfile.write(text)
            except Exception as error:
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
        f'[checkpoints]\nendpoint = "{store_origin}"\nbucket = "altitude-checkpoints"\n'
        f'region = "us-east-1"\npath_style = true\nout_of_band = true\n'
        f'access_key_id_env = "FIXTURE_S3_ACCESS_KEY"\n'
        f'secret_access_key_env = "FIXTURE_S3_SECRET_KEY"\n'
        f'max_checkpoint_bytes = 67108864\ntransfer_lifetime_secs = 120\n'
    )

    database = coordinator / "serve" / "altitude.db"

    def client_env(root, header=False):
        environment = {
            **env,
            "ALTITUDE_CONFIG_DIR": str(root / "config"),
            "ALTITUDE_DATA_DIR": str(root / "data"),
            "ALTITUDE_CACHE_DIR": str(root / "cache"),
        }
        if header:
            environment["ALTITUDE_REMOTE_HEADER"] = f"X-Gateway: {GATEWAY_SECRET}"
        return environment

    def write_client_config(root):
        config = (
            f'remotes = ["{endpoint}"]\n'
            '[defaults]\nagent = "pi"\n'
            '[[projects]]\n'
            f'id = "{PROJECT_ID}"\nname = "demo"\nagent = "pi"\n'
            'repository = "https://github.com/example/demo"\n'
            f'host = "{endpoint}"\n'
            '[projects.git_identity]\nname = "Fixture"\nemail = "fixture@example.com"\n'
        )
        (root / "config").mkdir(parents=True, exist_ok=True)
        (root / "config" / "config.toml").write_text(config)
        git_config = root / "data" / "vcs" / "github" / "profile" / "git" / "config"
        git_config.parent.mkdir(parents=True, exist_ok=True)
        git_config.write_text(
            "[user]\n\tname = Fixture\n\temail = fixture@example.com\n"
            "[commit]\n\tgpgsign = false\n"
        )

    write_client_config(cli_client)
    write_client_config(tui_client)
    write_client_config(wrong_client)
    write_client_config(machine2_client)
    write_client_config(tui_recovery_client)
    write_client_config(tui_removed_client)

    cli_env = client_env(cli_client, header=True)
    tui_env = client_env(tui_client, header=True)
    wrong_env = client_env(wrong_client)
    machine2_env = client_env(machine2_client, header=True)
    tui_recovery_env = client_env(tui_recovery_client, header=True)
    tui_removed_env = client_env(tui_removed_client, header=True)

    def remote_json(environment, *args):
        result = invoke(["remote", *args], extra_env=environment, wait=45)
        assert result.returncode == 0, f"remote {args}: {result.stderr[-600:]}"
        return json.loads(result.stdout)

    def history(database_path, task_id):
        with sqlite3.connect(database_path) as db:
            return [row[0] for row in db.execute(
                "select event_type from task_event_logs where task_id=? order by sequence",
                (task_id,))]

    def seed_pause(task_id, thread_id, tag):
        with sqlite3.connect(database) as db:
            row = db.execute(
                "select payload from task_event_logs where task_id=? and "
                "event_type='capsule_saved' order by sequence desc limit 1",
                (task_id,)).fetchone()
            assert row is not None, "the worker turn saved no capsule"
            capsule = json.loads(row[0])["data"]["capsule_path"]
            db.execute(
                "INSERT INTO task_event_logs (id, task_id, recorded_at_ms, payload) "
                "VALUES (?, ?, ?, ?)",
                (f"takeover-seed-thread-{tag}", task_id, 0,
                 json.dumps({"type": "thread_opened", "data": {"thread": {
                     "id": thread_id, "kind": "ready_for_review", "title": "Ready for review",
                     "body": "Looks good", "raised_at_ms": 0}}})),
            )
            db.execute(
                "INSERT INTO task_event_logs (id, task_id, recorded_at_ms, payload) "
                "VALUES (?, ?, ?, ?)",
                (f"takeover-seed-pause-{tag}", task_id, 0,
                 json.dumps({"type": "execution_paused", "data": {
                     "execution_status": "paused", "has_sandbox": False,
                     "has_capsule": True, "execution_pause_reason": "awaiting_operator",
                     "capsule_path": capsule}})),
            )
        return capsule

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
                 "ALTITUDE_CACHE_DIR": str(worker_cache),
                 "SSL_CERT_FILE": str(work / "root.pem")},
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
        assert S3_SECRET_KEY not in text and GATEWAY_SECRET not in text
        return child.returncode, text

    def prepare_worker_task(intent, delivery_id):
        submitted = remote_json(
            cli_env, "submit", "--endpoint", origin, "--coordinator", coordinator_id,
            "--project", PROJECT_ID, "--intent", intent, "--agent", "pi",
            "--delivery-id", delivery_id)
        task_id = submitted["task_id"]
        dispatched = once({"type": "tick"})
        assert dispatched.get("status") == "dispatched", dispatched
        code, log = run_worker(work / f"worker-{delivery_id}", delivery_id)
        assert "HTTPS turn recorded" in log, f"worker failed ({code}): {log[-1200:]}"
        capsule = seed_pause(task_id, f"t-{delivery_id}", delivery_id)
        released = once({"type": "tick"})
        assert released.get("status") == "idle", released
        names = history(database, task_id)
        assert names.count("turn_started") == 1, names
        assert names.count("transfer_staged") == 0, names
        assert names.count("sandbox_released") >= 1, names
        assert capsule.startswith("s3:"), capsule
        return task_id, capsule

    def local_db(root):
        return root / "data" / "altitude.db"

    def local_task_for(root, transfer_id, remote_task_id=None):
        if not local_db(root).exists():
            return []
        with sqlite3.connect(local_db(root)) as db:
            rows = db.execute(
                "select task_id, payload from task_event_logs "
                "where event_type='transfer_arriving'").fetchall()
        found = []
        for task_id, payload in rows:
            data = json.loads(payload)["data"]
            if data["transfer_id"] != transfer_id:
                continue
            if remote_task_id is not None and data.get("remote_task_id") != remote_task_id:
                continue
            found.append(task_id)
        return found

    def local_task_binding(root, local_id):
        with sqlite3.connect(local_db(root)) as db:
            row = db.execute(
                "select payload from task_event_logs where task_id=? "
                "and event_type='transfer_arriving' order by sequence asc limit 1",
                (local_id,)).fetchone()
            names = [r[0] for r in db.execute(
                "select event_type from task_event_logs where task_id=? order by sequence",
                (local_id,))]
            pause_reason = db.execute(
                "select json_extract(payload, '$.data.execution_pause_reason') "
                "from task_event_logs where task_id=? "
                "and json_extract(payload, '$.data.execution_pause_reason') is not null "
                "order by sequence desc limit 1", (local_id,)).fetchone()[0]
        assert row is not None
        return json.loads(row[0])["data"], names, pause_reason

    def pending_records(root):
        directory = root / "data" / "takeover-pending"
        if not directory.exists():
            return []
        assert stat.S_IMODE(directory.stat().st_mode) & 0o077 == 0
        records = []
        for path in sorted(directory.glob("*.json")):
            assert stat.S_IMODE(path.stat().st_mode) & 0o077 == 0
            records.append((path, json.loads(path.read_text())))
        return records

    def pending_for(root, remote_task_id):
        return [
            (path, record) for path, record in pending_records(root)
            if record["remote_task_id"] == remote_task_id
        ]

    def remote_staged_transfer(task_id):
        with sqlite3.connect(database) as db:
            row = db.execute(
                "select payload from task_event_logs where task_id=? "
                "and event_type='transfer_staged' order by sequence asc limit 1",
                (task_id,)).fetchone()
        assert row is not None, "the coordinator staged no transfer"
        return json.loads(row[0])["data"]["transfer_id"]

    def remote_task_removed(task_id):
        with sqlite3.connect(database) as db:
            row = db.execute("select removed_at_ms from tasks where id=?",
                             (task_id,)).fetchone()
        return row[0] is not None if row else False

    def capsule_path_from_local(root, task_id):
        with sqlite3.connect(local_db(root)) as db:
            row = db.execute(
                "select payload from task_event_logs where task_id=? "
                "and event_type='capsule_saved' order by sequence desc limit 1",
                (task_id,)).fetchone()
        assert row is not None, "local takeover recorded no capsule"
        return Path(json.loads(row[0])["data"]["capsule_path"])

    def check_local_landing(root, local_id, transfer_id, remote_task_id):
        binding, names, pause_reason = local_task_binding(root, local_id)
        assert binding["transfer_id"] == transfer_id, binding
        assert binding["source"] == coordinator_id, binding
        assert binding["remote_task_id"] == remote_task_id, binding
        assert binding["owner"] == operator_id, binding
        with sqlite3.connect(local_db(root)) as db:
            owner = db.execute(
                "select json_extract(payload, '$.data.operator_id') from task_event_logs "
                "where task_id=? and event_type='intent_expressed' order by sequence asc limit 1",
                (local_id,)).fetchone()[0]
            status = db.execute(
                "select json_extract(payload, '$.data.execution_status') from task_event_logs "
                "where task_id=? and json_extract(payload, '$.data.execution_status') is not null "
                "order by sequence desc limit 1", (local_id,)).fetchone()[0]
            has_capsule = db.execute(
                "select json_extract(payload, '$.data.has_capsule') from task_event_logs "
                "where task_id=? and json_extract(payload, '$.data.has_capsule') is not null "
                "order by sequence desc limit 1", (local_id,)).fetchone()[0]
        assert owner == operator_id, (owner, operator_id)
        assert names.count("transfer_arriving") == 1, names
        assert names.count("capsule_saved") == 1, names
        assert names.count("transfer_landed") == 1, names
        assert status in ("paused", "running"), status
        assert pause_reason in ("awaiting_operator",), pause_reason
        assert has_capsule in (1, True), has_capsule
        path = capsule_path_from_local(root, local_id)
        assert path.is_file(), path
        assert path.is_relative_to(root / "data" / "snapshots"), path
        assert stat.S_IMODE(path.stat().st_mode) & 0o077 == 0, oct(path.stat().st_mode)
        contents = path.read_bytes()
        assert MARKER.encode() in contents, "the local checkpoint did not carry the workspace marker"
        return path

    try:
        assert once({"type": "tick"}).get("status") == "idle"

        # Task A: a real worker checkpoint for the CLI takeover path.
        task_a, _ = prepare_worker_task("Produce a checkpoint for CLI takeover.",
                                        "takeover-a")

        # Pending work is refused; no handoff is staged.
        pending = remote_json(
            cli_env, "submit", "--endpoint", origin, "--coordinator", coordinator_id,
            "--project", PROJECT_ID, "--intent", "Not paused yet.", "--agent", "pi",
            "--delivery-id", "takeover-pending")
        refused = invoke(
            ["remote", "takeover", pending["task_id"], "--endpoint", origin,
             "--coordinator", coordinator_id], extra_env=cli_env, wait=30)
        assert refused.returncode != 0 and "not paused" in refused.stderr, refused.stderr
        assert history(database, pending["task_id"]).count("transfer_staged") == 0
        with sqlite3.connect(database) as db:
            db.execute("update tasks set removed_at_ms=1 where id=?", (pending["task_id"],))

        # A paused task with no portable checkpoint is refused.
        created = invoke([*host, "task", "create", "--operator", operator_id,
                          "--project", PROJECT_ID, "--intent", "No checkpoint.",
                          "--delivery-id", "takeover-no-checkpoint"],
                         extra_env=coordinator_env)
        assert created.returncode == 0, created.stderr[-400:]
        no_checkpoint_task = created.stdout.strip().split()[-1]
        with sqlite3.connect(database) as db:
            db.execute(
                "INSERT INTO task_event_logs (id, task_id, recorded_at_ms, payload) "
                "VALUES (?, ?, ?, ?)",
                ("takeover-no-checkpoint-pause", no_checkpoint_task, 0,
                 json.dumps({"type": "execution_paused", "data": {
                     "execution_status": "paused", "has_sandbox": False,
                     "has_capsule": False, "execution_pause_reason": "awaiting_operator",
                     "capsule_path": ""}})),
            )
        refused = invoke(
            ["remote", "takeover", no_checkpoint_task, "--endpoint", origin,
             "--coordinator", coordinator_id], extra_env=cli_env, wait=30)
        assert refused.returncode != 0 and "portable checkpoint" in refused.stderr, refused.stderr
        assert history(database, no_checkpoint_task).count("transfer_staged") == 0
        with sqlite3.connect(database) as db:
            db.execute("update tasks set removed_at_ms=1 where id=?", (no_checkpoint_task,))

        # An actively running task is refused at its pause boundary too.
        created = invoke([*host, "task", "create", "--operator", operator_id,
                          "--project", PROJECT_ID, "--intent", "Still running.",
                          "--delivery-id", "takeover-running"],
                         extra_env=coordinator_env)
        assert created.returncode == 0, created.stderr[-400:]
        running_task = created.stdout.strip().split()[-1]
        with sqlite3.connect(database) as db:
            db.execute(
                "INSERT INTO task_event_logs (id, task_id, recorded_at_ms, payload) "
                "VALUES (?, ?, ?, ?)",
                ("takeover-running-turn", running_task, 0,
                 json.dumps({"type": "turn_started", "data": {
                     "execution_status": "running", "turn_id": "turn-running",
                     "sandbox_id": "https-running", "execution_mode": "autopilot"}})),
            )
        refused = invoke(
            ["remote", "takeover", running_task, "--endpoint", origin,
             "--coordinator", coordinator_id], extra_env=cli_env, wait=30)
        assert refused.returncode != 0 and "not paused" in refused.stderr, refused.stderr
        with sqlite3.connect(database) as db:
            db.execute("update tasks set removed_at_ms=1 where id=?", (running_task,))

        # A different operator cannot take over the task or learn its existence.
        refused = invoke(
            ["remote", "takeover", task_a, "--endpoint", origin,
             "--coordinator", coordinator_id], extra_env=wrong_env, wait=30)
        assert refused.returncode != 0 and "no such task" in refused.stderr, refused.stderr
        assert history(database, task_a).count("transfer_staged") == 0
        if local_db(wrong_client).exists():
            with sqlite3.connect(local_db(wrong_client)) as db:
                assert db.execute("select count(*) from tasks").fetchone()[0] == 0
        print("pending, missing-checkpoint and wrong-owner takeovers were refused", flush=True)

        # CLI takeover with a lost stage acknowledgement and a lost confirm ack.
        dropped.clear()
        transfer_a = "11111111-2222-4333-8444-555555555555"
        taken = invoke(
            ["remote", "takeover", task_a, "--endpoint", origin,
             "--coordinator", coordinator_id, "--transfer-id", transfer_a],
            extra_env=cli_env, wait=60)
        assert taken.returncode == 0, taken.stderr[-1200:]
        receipt_a = json.loads(taken.stdout)
        assert receipt_a["status"] == "task_taken_over", receipt_a
        assert receipt_a["remote_task_id"] == task_a, receipt_a
        assert receipt_a["transfer_id"] == transfer_a, receipt_a
        local_a = receipt_a["task_id"]
        stage_ops = [row for row in operations
                     if row[0] == "/operator/takeover" and row[1] == transfer_a
                     and row[4] == task_a]
        assert len(stage_ops) == 2 and stage_ops[0][1] == stage_ops[1][1], stage_ops
        confirm_ops = [row for row in operations
                       if row[0] == "/operator/takeover_confirm" and row[1] == transfer_a
                       and row[4] == task_a]
        assert len(confirm_ops) == 2 and confirm_ops[0][1] == confirm_ops[1][1], confirm_ops
        names = history(database, task_a)
        assert names.count("transfer_staged") == 1, names
        assert names.count("transfer_committed") == 1, names
        with sqlite3.connect(database) as db:
            removed = db.execute("select removed_at_ms from tasks where id=?",
                                 (task_a,)).fetchone()[0]
        assert removed is not None, "the coordinator still keeps the taken-over task"
        after_takeover = remote_json(
            cli_env, "task", task_a, "--endpoint", origin,
            "--coordinator", coordinator_id)
        assert after_takeover["status"] == "not_found", after_takeover
        assert once({"type": "tick"}).get("status") == "idle"
        assert history(database, task_a).count("turn_started") == 1
        assert local_task_for(cli_client, transfer_a, task_a) == [local_a]
        check_local_landing(cli_client, local_a, transfer_a, task_a)
        retried = invoke(
            ["remote", "takeover", task_a, "--endpoint", origin,
             "--coordinator", coordinator_id, "--transfer-id", transfer_a],
            extra_env=cli_env, wait=45)
        assert retried.returncode == 0, retried.stderr[-800:]
        retry_receipt = json.loads(retried.stdout)
        assert retry_receipt["task_id"] == local_a, retry_receipt
        assert local_task_for(cli_client, transfer_a, task_a) == [local_a]
        assert history(database, task_a).count("transfer_committed") == 1
        print("CLI takeover retried both lost acks, fetched the checkpoint directly and confirmed once",
              flush=True)

        # The local TUI restores that checkpoint into an operator shell.
        local_a_name = local_a.split("_", 1)[1] if "_" in local_a else local_a
        (cli_client / "home").mkdir(exist_ok=True)
        (tui_client / "home").mkdir(exist_ok=True)
        with Tui(binary, str(cli_client), rows=44, cols=140,
                 environment={**cli_env, "HOME": str(cli_client / "home"),
                              "ALTITUDE_ISOLATION": "testbed",
                              "ALTITUDE_TESTBED_DISPOSABLE_HOME": "1"}) as tui:
            tui.wait_for(local_a_name, timeout=25)
            tui.key("ctrl-enter")
            tui.wait_for("speak directly", timeout=10)
            tui.key("enter")
            tui.wait_for("Pi - ", timeout=75)
            tui.send("cat /tmp/takeover-proof.txt\r")
            tui.wait_for(MARKER, timeout=30)
            assert MARKER in tui.text(), tui.text()
        print("local TUI resumed the CLI-landed task in a restored operator sandbox", flush=True)

        # Reusing an explicit transfer id for another remote task is rejected before
        # staging or removal, both locally and on the coordinator.
        task_c, _ = prepare_worker_task("Produce a checkpoint for collision checks.",
                                        "takeover-c")
        capsule_a_before = capsule_path_from_local(cli_client, local_a).read_bytes()
        local_a_names_before = local_task_binding(cli_client, local_a)[1]
        local_count_before = len(local_task_for(cli_client, transfer_a, task_a))
        assert pending_for(cli_client, task_c) == []
        assert pending_for(cli_client, task_a) == []
        refused = invoke(
            ["remote", "takeover", task_c, "--endpoint", origin,
             "--coordinator", coordinator_id, "--transfer-id", transfer_a],
            extra_env=cli_env, wait=45)
        assert refused.returncode != 0 and "already bound locally" in refused.stderr, refused.stderr
        assert history(database, task_c).count("transfer_staged") == 0
        assert not remote_task_removed(task_c)
        assert pending_for(cli_client, task_c) == []
        assert local_task_for(cli_client, transfer_a, task_a) == [local_a]
        assert len(local_task_for(cli_client, transfer_a, task_a)) == local_count_before
        assert capsule_path_from_local(cli_client, local_a).read_bytes() == capsule_a_before
        assert local_task_binding(cli_client, local_a)[1] == local_a_names_before
        # Another local machine with the same operator key has no local binding,
        # so the coordinator's cross-task collision check is what refuses it.
        refused = invoke(
            ["remote", "takeover", task_c, "--endpoint", origin,
             "--coordinator", coordinator_id, "--transfer-id", transfer_a],
            extra_env=machine2_env, wait=45)
        assert refused.returncode != 0, refused.stdout
        assert "already bound to another task" in refused.stderr, refused.stderr
        assert "cleared the collided pending transfer" in refused.stderr, refused.stderr
        assert history(database, task_c).count("transfer_staged") == 0
        assert not remote_task_removed(task_c)
        assert pending_for(machine2_client, task_c) == []
        if local_db(machine2_client).exists():
            with sqlite3.connect(local_db(machine2_client)) as db:
                assert db.execute("select count(*) from tasks").fetchone()[0] == 0
        # The collision only clears that task's definitive bad pending id; a normal
        # retry without editing private files or retaining a UUID succeeds fresh.
        taken_c = invoke(
            ["remote", "takeover", task_c, "--endpoint", origin,
             "--coordinator", coordinator_id], extra_env=machine2_env, wait=60)
        assert taken_c.returncode == 0, taken_c.stderr[-1000:]
        receipt_c = json.loads(taken_c.stdout)
        transfer_c = receipt_c["transfer_id"]
        assert transfer_c != transfer_a and receipt_c["task_id"] != local_a
        assert remote_task_removed(task_c)
        assert pending_for(machine2_client, task_c) == []
        assert local_task_for(machine2_client, transfer_c, task_c) == [receipt_c["task_id"]]
        check_local_landing(machine2_client, receipt_c["task_id"], transfer_c, task_c)
        assert capsule_path_from_local(cli_client, local_a).read_bytes() == capsule_a_before
        assert local_task_binding(cli_client, local_a)[1] == local_a_names_before
        print("same transfer id on a second remote task was refused; first local task stayed intact",
              flush=True)

        # All stage retries lost after the coordinator staged: the pending identity
        # survives the failed CLI process and the next invocation recovers it.
        task_d, _ = prepare_worker_task("Produce a checkpoint for stage-loss recovery.",
                                        "takeover-d")
        outage["/operator/takeover"] = True
        dropped.clear()
        failed_d = invoke(
            ["remote", "takeover", task_d, "--endpoint", origin,
             "--coordinator", coordinator_id], extra_env=cli_env, wait=60)
        assert failed_d.returncode != 0, failed_d.stdout
        assert "pending takeover" in failed_d.stderr and "retry this takeover" in failed_d.stderr, failed_d.stderr
        pending_d = pending_for(cli_client, task_d)
        assert len(pending_d) == 1, pending_d
        record_d = pending_d[0][1]
        transfer_d = record_d["transfer_id"]
        assert record_d["coordinator"] == coordinator_id and record_d["owner"] == operator_id
        assert transfer_d == remote_staged_transfer(task_d)
        assert transfer_d in failed_d.stderr
        assert history(database, task_d).count("transfer_staged") == 1
        assert not remote_task_removed(task_d)
        assert local_task_for(cli_client, transfer_d, task_d) == []
        outage.clear()
        recovered_d = invoke(
            ["remote", "takeover", task_d, "--endpoint", origin,
             "--coordinator", coordinator_id], extra_env=cli_env, wait=60)
        assert recovered_d.returncode == 0, recovered_d.stderr[-1000:]
        receipt_d = json.loads(recovered_d.stdout)
        assert receipt_d["transfer_id"] == transfer_d, (receipt_d, transfer_d)
        assert pending_for(cli_client, task_d) == []
        assert remote_task_removed(task_d)
        assert local_task_for(cli_client, transfer_d, task_d) == [receipt_d["task_id"]]
        check_local_landing(cli_client, receipt_d["task_id"], transfer_d, task_d)
        print("pending transfer identity recovered a lost stage acknowledgement after restart",
              flush=True)

        # All confirm retries lost after local landing: the local task is fenced as
        # a transfer, not runnable, and a restart finishes the same landing without
        # retaining the UUID.
        task_e, _ = prepare_worker_task("Produce a checkpoint for confirm-loss recovery.",
                                        "takeover-e")
        outage["/operator/takeover_confirm"] = True
        dropped.clear()
        failed_e = invoke(
            ["remote", "takeover", task_e, "--endpoint", origin,
             "--coordinator", coordinator_id], extra_env=cli_env, wait=60)
        assert failed_e.returncode != 0, failed_e.stdout
        assert "pending takeover" in failed_e.stderr, failed_e.stderr
        pending_e = pending_for(cli_client, task_e)
        assert len(pending_e) == 1, pending_e
        transfer_e = pending_e[0][1]["transfer_id"]
        assert transfer_e == remote_staged_transfer(task_e)
        assert remote_task_removed(task_e)
        assert history(database, task_e).count("transfer_committed") == 1
        local_e = local_task_for(cli_client, transfer_e, task_e)
        assert len(local_e) == 1, local_e
        local_e = local_e[0]
        binding_e, names_e, pause_e = local_task_binding(cli_client, local_e)
        assert binding_e["remote_task_id"] == task_e and binding_e["owner"] == operator_id
        assert names_e.count("transfer_arriving") == 1
        assert names_e.count("capsule_saved") == 1
        assert names_e.count("transfer_landed") == 0
        assert pause_e == "transfer", pause_e
        assert capsule_path_from_local(cli_client, local_e).is_file()
        outage.clear()
        recovered_e = invoke(
            ["remote", "takeover", task_e, "--endpoint", origin,
             "--coordinator", coordinator_id], extra_env=cli_env, wait=60)
        assert recovered_e.returncode == 0, recovered_e.stderr[-1000:]
        receipt_e = json.loads(recovered_e.stdout)
        assert receipt_e["transfer_id"] == transfer_e, (receipt_e, transfer_e)
        assert receipt_e["task_id"] == local_e, receipt_e
        assert pending_for(cli_client, task_e) == []
        assert local_task_for(cli_client, transfer_e, task_e) == [local_e]
        check_local_landing(cli_client, local_e, transfer_e, task_e)
        print("pending transfer identity recovered a lost confirm without duplicating the landing",
              flush=True)

        # A lost stage response followed by an unavailable capability refusal
        # must keep the pending identity: the server may already have staged the
        # task, and retrying the same saved id recovers it once the object is back.
        task_h, _ = prepare_worker_task("Produce a checkpoint for capability-loss recovery.",
                                        "takeover-h")
        lose_stage_then_unavailable.add(task_h)
        dropped.clear()
        failed_h = invoke(
            ["remote", "takeover", task_h, "--endpoint", origin,
             "--coordinator", coordinator_id], extra_env=cli_env, wait=60)
        assert failed_h.returncode != 0, failed_h.stdout
        assert "portable checkpoint" in failed_h.stderr, failed_h.stderr
        assert "pending takeover" in failed_h.stderr, failed_h.stderr
        pending_h = pending_for(cli_client, task_h)
        assert len(pending_h) == 1, pending_h
        transfer_h = pending_h[0][1]["transfer_id"]
        assert transfer_h == remote_staged_transfer(task_h)
        assert history(database, task_h).count("transfer_staged") == 1
        assert history(database, task_h).count("transfer_committed") == 0
        assert not remote_task_removed(task_h)
        assert local_task_for(cli_client, transfer_h, task_h) == []
        store_unavailable["on"] = False
        recovered_h = invoke(
            ["remote", "takeover", task_h, "--endpoint", origin,
             "--coordinator", coordinator_id], extra_env=cli_env, wait=60)
        assert recovered_h.returncode == 0, recovered_h.stderr[-1000:]
        receipt_h = json.loads(recovered_h.stdout)
        assert receipt_h["transfer_id"] == transfer_h, (receipt_h, transfer_h)
        assert pending_for(cli_client, task_h) == []
        assert remote_task_removed(task_h)
        assert local_task_for(cli_client, transfer_h, task_h) == [receipt_h["task_id"]]
        check_local_landing(cli_client, receipt_h["task_id"], transfer_h, task_h)
        print("pending identity survived a lost stage ack plus capability refusal and recovered once",
              flush=True)

        # Task B: a real worker checkpoint for the TUI HTTPS takeover path.
        task_b, _ = prepare_worker_task("Produce a checkpoint for TUI takeover.",
                                        "takeover-b")

        # TUI HTTPS takeover of Task B, again retrying a lost stage and confirm ack.
        dropped.clear()
        remote_b_name = task_b.split("_", 1)[1] if "_" in task_b else task_b
        with Tui(binary, str(tui_client), rows=44, cols=140,
                 environment={**tui_env, "HOME": str(tui_client / "home"),
                              "ALTITUDE_ISOLATION": "testbed",
                              "ALTITUDE_TESTBED_DISPOSABLE_HOME": "1"}) as tui:
            tui.wait_for(remote_b_name, timeout=30)
            tui.key("ctrl-enter")
            tui.wait_for("speak directly", timeout=10)
            tui.key("enter")
            tui.wait_for("Pi - ", timeout=90)
            tui.send("cat /tmp/takeover-proof.txt\r")
            tui.wait_for(MARKER, timeout=30)
            assert MARKER in tui.text(), tui.text()
        stage_b = [row for row in operations
                   if row[0] == "/operator/takeover" and row[1] and row[2] == "task_takeover"
                   and row[4] == task_b]
        assert len(stage_b) == 2, stage_b
        transfer_b = stage_b[0][1]
        assert len(set(row[1] for row in stage_b)) == 1, stage_b
        assert history(database, task_b).count("transfer_staged") == 1
        assert history(database, task_b).count("transfer_committed") == 1
        assert remote_task_removed(task_b)
        local_b = local_task_for(tui_client, transfer_b, task_b)
        assert len(local_b) == 1, local_b
        check_local_landing(tui_client, local_b[0], transfer_b, task_b)
        print("TUI took over the HTTPS task with lost-ack retries and restored its checkpoint", flush=True)

        # A TUI restart recovers the same pending transfer id after all stage retries
        # were lost, without the operator retaining the UUID.
        task_f, _ = prepare_worker_task("Produce a checkpoint for TUI restart recovery.",
                                        "takeover-f")
        (tui_recovery_client / "home").mkdir(exist_ok=True)
        remote_f_name = task_f.split("_", 1)[1] if "_" in task_f else task_f
        outage["/operator/takeover"] = True
        dropped.clear()
        with Tui(binary, str(tui_recovery_client), rows=44, cols=140,
                 environment={**tui_recovery_env, "HOME": str(tui_recovery_client / "home"),
                              "ALTITUDE_ISOLATION": "testbed",
                              "ALTITUDE_TESTBED_DISPOSABLE_HOME": "1"}) as tui:
            tui.wait_for(remote_f_name, timeout=30)
            tui.key("ctrl-enter")
            tui.wait_for("speak directly", timeout=10)
            tui.key("enter")
            tui.wait_for("pending takeover", timeout=40)
        pending_f = pending_for(tui_recovery_client, task_f)
        assert len(pending_f) == 1, pending_f
        transfer_f = pending_f[0][1]["transfer_id"]
        assert transfer_f == remote_staged_transfer(task_f)
        assert not remote_task_removed(task_f)
        if local_db(tui_recovery_client).exists():
            with sqlite3.connect(local_db(tui_recovery_client)) as db:
                assert db.execute("select count(*) from tasks").fetchone()[0] == 0
        outage.clear()
        with Tui(binary, str(tui_recovery_client), rows=44, cols=140,
                 environment={**tui_recovery_env, "HOME": str(tui_recovery_client / "home"),
                              "ALTITUDE_ISOLATION": "testbed",
                              "ALTITUDE_TESTBED_DISPOSABLE_HOME": "1"}) as tui:
            tui.wait_for(remote_f_name, timeout=30)
            tui.key("ctrl-enter")
            tui.wait_for("speak directly", timeout=10)
            tui.key("enter")
            tui.wait_for("Pi - ", timeout=90)
            tui.send("cat /tmp/takeover-proof.txt\r")
            tui.wait_for(MARKER, timeout=30)
        ops_f = [row for row in operations
                 if row[0] == "/operator/takeover" and row[4] == task_f]
        assert len(ops_f) >= 5, ops_f
        assert all(row[1] == transfer_f for row in ops_f), ops_f
        assert pending_for(tui_recovery_client, task_f) == []
        assert remote_task_removed(task_f)
        assert history(database, task_f).count("transfer_staged") == 1
        assert history(database, task_f).count("transfer_committed") == 1
        local_f = local_task_for(tui_recovery_client, transfer_f, task_f)
        assert len(local_f) == 1, local_f
        check_local_landing(tui_recovery_client, local_f[0], transfer_f, task_f)
        print("TUI restart recovered the same pending transfer id and landed once", flush=True)

        # TUI recovery after remote removal on a lost confirm: the local task is
        # not runnable while paused as transfer, and taking it over in the TUI
        # resumes the same pending transfer id to confirmed AwaitingOperator.
        task_g, _ = prepare_worker_task("Produce a checkpoint for TUI removed recovery.",
                                        "takeover-g")
        (tui_removed_client / "home").mkdir(exist_ok=True)
        remote_g_name = task_g.split("_", 1)[1] if "_" in task_g else task_g
        outage["/operator/takeover_confirm"] = True
        dropped.clear()
        with Tui(binary, str(tui_removed_client), rows=44, cols=140,
                 environment={**tui_removed_env, "HOME": str(tui_removed_client / "home"),
                              "ALTITUDE_ISOLATION": "testbed",
                              "ALTITUDE_TESTBED_DISPOSABLE_HOME": "1"}) as tui:
            tui.wait_for(remote_g_name, timeout=30)
            tui.key("ctrl-enter")
            tui.wait_for("speak directly", timeout=10)
            tui.key("enter")
            tui.wait_for("pending takeover", timeout=40)
        pending_g = pending_for(tui_removed_client, task_g)
        assert len(pending_g) == 1, pending_g
        transfer_g = pending_g[0][1]["transfer_id"]
        assert transfer_g == remote_staged_transfer(task_g)
        assert remote_task_removed(task_g)
        assert history(database, task_g).count("transfer_committed") == 1
        local_g = local_task_for(tui_removed_client, transfer_g, task_g)
        assert len(local_g) == 1, local_g
        local_g = local_g[0]
        _, names_g, pause_g = local_task_binding(tui_removed_client, local_g)
        assert names_g.count("transfer_landed") == 0
        assert pause_g == "transfer", pause_g
        outage.clear()
        local_g_name = local_g.split("_", 1)[1] if "_" in local_g else local_g
        with Tui(binary, str(tui_removed_client), rows=44, cols=140,
                 environment={**tui_removed_env, "HOME": str(tui_removed_client / "home"),
                              "ALTITUDE_ISOLATION": "testbed",
                              "ALTITUDE_TESTBED_DISPOSABLE_HOME": "1"}) as tui:
            tui.wait_for(local_g_name, timeout=30)
            tui.key("ctrl-enter")
            tui.wait_for("speak directly", timeout=10)
            tui.key("enter")
            tui.wait_for("Pi - ", timeout=90)
            tui.send("cat /tmp/takeover-proof.txt\r")
            tui.wait_for(MARKER, timeout=30)
        assert pending_for(tui_removed_client, task_g) == []
        assert local_task_for(tui_removed_client, transfer_g, task_g) == [local_g]
        check_local_landing(tui_removed_client, local_g, transfer_g, task_g)
        print("TUI recovered a lost confirm after remote removal into a runnable local task", flush=True)

        # No archive travelled through the coordinator body, and no credential leaked.
        assert takeover_responses, "no takeover response was observed"
        for task_id, raw in takeover_responses:
            assert len(raw) < 256 * 1024, (task_id, len(raw))
            assert MARKER.encode() not in raw, "the checkpoint archive reached the coordinator body"
            text = raw.decode()
            assert "capsule_base64" not in text and "work.tar" not in text, text[:200]
            assert S3_SECRET_KEY not in text and GATEWAY_SECRET not in text
            document = json.loads(text)
            assert document["checkpoint"]["transfer"]["method"] == "get"
            assert document["checkpoint"]["transfer"]["url"].startswith(store_origin + "/"), document
        store_gets = [row for row in store_requests if row[0] == "GET"]
        assert len(store_gets) >= 2, store_gets
        for method, path, headers in store_requests:
            lowered = {name.lower(): value for name, value in headers.items()}
            assert "x-gateway" not in lowered, (method, path, lowered.keys())
            assert GATEWAY_SECRET not in json.dumps(headers), (method, path)
            assert S3_SECRET_KEY not in json.dumps(headers), (method, path)
            if method == "GET":
                query = parse_qs(urlparse(path).query)
                assert "X-Amz-Signature" in query, path
        assert any(operation == "GET" for operation, _, _ in store_requests)
        for _, text in takeover_responses:
            assert GATEWAY_SECRET not in text.decode()
            assert S3_SECRET_KEY not in text.decode()
        assert S3_SECRET_KEY not in taken.stdout and S3_SECRET_KEY not in taken.stderr
        assert GATEWAY_SECRET not in taken.stdout and GATEWAY_SECRET not in taken.stderr
        assert not failures, f"shim failures: {failures}"
        assert not store_failures, f"store failures: {store_failures}"
        print(
            "PASS: authenticated operator takeover staged, fetched a signed scoped checkpoint, "
            "fenced and removed remote ownership, retried lost acks, and restored locally in "
            "the TUI without credentials or archive in coordinator responses",
            flush=True,
        )
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=3)
        store.shutdown()
        store.server_close()
        store_thread.join(timeout=3)
