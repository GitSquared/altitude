"""Loopback-only HTTPS smoke for a real Altitude worker + serve-once binary.
Run with a disposable Linux container and a verified local test binary. This
creates no public listener, contacts no provider and uses a temporary SQLite DB.
"""
import argparse
import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import queue
import ssl
import subprocess
import tempfile
import threading
import time

parser = argparse.ArgumentParser()
parser.add_argument("binary", type=Path)
ns = parser.parse_args()
binary = ns.binary.resolve(strict=True)

with tempfile.TemporaryDirectory(prefix="altitude-worker-smoke-") as directory:
    work = Path(directory)
    coordinator = work / "coordinator"
    worker = work / "worker"
    coordinator.mkdir()
    worker.mkdir()
    host = ["serve", "--data-dir", str(coordinator)]
    # Only dedicated temp data/config can be reached by this smoke.
    cfg = coordinator / "serve.toml"
    cfg.write_text('listen = "127.0.0.1:0"\n[store]\nkind = "sqlite"\n')
    host[1:1] = ["--config", str(cfg)]
    # Run both clients with an isolated home: the fixture must not load a
    # developer's real DB, cloud credentials, or persistent worker identity.
    home = work / "home"
    home.mkdir()
    env = {"PATH": os.environ.get("PATH", os.defpath), "HOME": str(home),
           "XDG_CONFIG_HOME": str(home / "config"), "XDG_DATA_HOME": str(home / "data"),
           "TMPDIR": str(work), "NO_PROXY": "127.0.0.1", "no_proxy": "127.0.0.1"}
    def invoke(args, payload=None):
        return subprocess.run([binary, *args], input=payload, capture_output=True,
                              text=True, timeout=9, check=False, env=env)

    def grant_for(name, https):
        result = invoke([*host, "worker-token", "--name", name, *(["--https"] if https else [])])
        assert result.returncode == 0, "could not mint the local fixture grant"
        grant = result.stdout.strip()
        assert len(grant) == 64
        return grant

    grant = grant_for("fixture", True)
    iroh = grant_for("fixture", False)
    assert iroh != grant

    def openssl(*args):
        subprocess.run(["openssl", *args], cwd=work, check=True, stdout=subprocess.DEVNULL,
                       stderr=subprocess.DEVNULL, timeout=10)
    openssl("req","-x509","-newkey","rsa:2048","-nodes","-days","1","-subj","/CN=altitude test root",
            "-addext","basicConstraints=critical,CA:TRUE","-keyout","root.key","-out","root.pem")
    openssl("req","-new","-newkey","rsa:2048","-nodes","-subj","/CN=127.0.0.1",
            "-keyout","server.key","-out","server.csr")
    (work / "ext").write_text("subjectAltName=IP:127.0.0.1\nbasicConstraints=critical,CA:FALSE\n")
    openssl("x509","-req","-in","server.csr","-CA","root.pem","-CAkey","root.key","-CAcreateserial",
            "-out","server.pem","-days","1","-extfile","ext")

    receipts = queue.Queue()
    failures = queue.Queue()
    class Shim(BaseHTTPRequestHandler):
        def log_message(self, *_): pass
        def do_POST(self):
            self.connection.settimeout(10)
            if self.path != "/worker":
                self.send_error(404)
                return
            auth = self.headers.get("Authorization", "")
            try:
                length = int(self.headers.get("Content-Length", "0"))
                if not auth.startswith("Bearer ") or not 1 <= length <= 2048:
                    self.send_error(400)
                    return
                body = json.loads(self.rfile.read(length))
                envelope = {"version":1,"request":{"type":"worker","grant":auth[7:],"request":body}}
                proc = invoke([*host, "once", "--json"], json.dumps(envelope))
                doc = json.loads(proc.stdout)
                if auth[7:] in proc.stdout or auth[7:] in proc.stderr:
                    raise RuntimeError("fixture grant unexpectedly appeared in child output")
                bodies = {"worker_challenge": 200, "worker_admitted": 200, "worker_refused": 403,
                          "input_refused": 400, "unavailable": 503}
                status = bodies.get(doc.get("status"), 500)
                receipts.put((body.get("action"), body.get("operation"), doc.get("status")))
                text = json.dumps(doc).encode()
                self.send_response(status)
                self.send_header("Content-Type","application/json")
                self.send_header("Content-Length",str(len(text)))
                self.end_headers()
                self.wfile.write(text)
            except Exception as exc:
                # Record only the exception type. Inputs can contain a grant.
                failures.put(type(exc).__name__)
                self.send_error(500)

    server = ThreadingHTTPServer(("127.0.0.1",0),Shim)
    tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    tls.minimum_version = ssl.TLSVersion.TLSv1_2
    tls.load_cert_chain(work/"server.pem",work/"server.key")
    server.socket = tls.wrap_socket(server.socket,server_side=True)
    thread = threading.Thread(target=server.serve_forever,daemon=True)
    thread.start()
    p = server.server_address[1]
    ctx = ssl.create_default_context(cafile=str(work/"root.pem"))
    def call(token, name):
        conn = http.client.HTTPSConnection("127.0.0.1",p,context=ctx,timeout=10)
        try:
            conn.request("POST","/worker",body=json.dumps({"action":"challenge","worker":name,"operation":"register"}),
                         headers={"Authorization":"Bearer "+token,"Content-Type":"application/json"})
            result = conn.getresponse()
            result.read()
            return result.status
        finally:
            conn.close()

    assert call(iroh,"fixture")==403
    assert call(grant,"wrong-name")==403
    # This points the test process at the unique locally generated CA. Never
    # disable the HTTPS client’s certificate or hostname checks.
    env.update(SSL_CERT_FILE=str(work/"root.pem"), NO_PROXY="127.0.0.1", no_proxy="127.0.0.1")
    child = subprocess.Popen([binary,"serve","--data-dir",worker,"worker","--yes","--name","fixture",
                              "--token",grant,"--master",f"https://127.0.0.1:{p}/worker"],
                             stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, env=env)
    try:
        until=time.monotonic()+34
        proved=set()
        while time.monotonic()<until:
            if child.poll() is not None:
                break
            try:
                action, operation, status = receipts.get(timeout=.6)
            except queue.Empty:
                if not failures.empty():
                    raise RuntimeError(f"loopback fixture failed: {failures.get_nowait()}")
                continue
            if (action,status)==("prove","worker_admitted"):
                proved.add(operation)
            if proved=={"register","heartbeat"}:
                break
        assert proved=={"register","heartbeat"}, f"missing worker proofs: {sorted({'register', 'heartbeat'} - proved)}"
        print("PASS: real CLI registered and renewed; Iroh and wrong-name grants rejected")
    finally:
        if child.poll() is None:
            child.terminate()
            try: child.wait(timeout=5)
            except subprocess.TimeoutExpired: child.kill(); child.wait()
        stdout, stderr = child.communicate()
        assert grant not in stdout and grant not in stderr
        server.shutdown()
        server.server_close()
        thread.join(timeout=3)
