"""Loopback-only HTTPS smoke for a real Altitude worker + serve-once binary.
Run with a disposable Linux container and a verified local test binary. This
creates no public listener, contacts no provider and uses a temporary SQLite DB.
"""
import argparse,sqlite3,tarfile,shutil
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import ssl
import subprocess
import tempfile
import threading

parser = argparse.ArgumentParser()
parser.add_argument("binary", type=Path)
parser.add_argument("--failed-restart",action="store_true",help="verify fail-closed redelivery after a real blocked launch (not a success proof)")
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

    statuses=[]
    errors=[]
    committed=[]
    saved=[]
    disconnected = True
    drop_register = True
    drop_accept = True
    register_drops = 0
    accept_drops = 0
    def once(request):
        proc=invoke([*host,"once","--json"],json.dumps({"version":1,"request":request}))
        try: return json.loads(proc.stdout)
        except Exception as e: raise RuntimeError(f"unreadable CLI result {proc.returncode}") from e
    class Shim(BaseHTTPRequestHandler):
        def log_message(self,*a): pass
        def do_POST(self):
            global register_drops, accept_drops
            self.connection.settimeout(15)
            try:
                assert self.path=="/worker"
                token=self.headers["Authorization"].removeprefix("Bearer ")
                length=int(self.headers["Content-Length"])
                assert 0<length<1_400_000
                body=json.loads(self.rfile.read(length))
                req={"type":"worker","grant":token,"request":body}
                if body["action"]=="finish" and disconnected:
                    assert not ns.failed_restart, "the native worker executed; run the normal path"
                    # Simulate lost connectivity after execution but before the
                    # coordinator sees a result. The next process must redeliver.
                    saved.append(body["completion"])
                    self.close_connection=True
                    return
                if body["action"]=="finish" and not committed:
                    assert saved and all(x==body["completion"] for x in saved)
                    bad=json.loads(json.dumps(req))
                    bad["request"]["completion"]["output"]["model"]="tampered"
                    assert once(bad)["status"]=="worker_refused", "tampered completion accepted"
                doc=once(req)
                statuses.append((body["action"],body.get("operation"),doc["status"]))
                assert token not in str(doc)
                if doc["status"]=="worker_admitted" and doc.get("offer") and drop_register:
                    if not register_drops:
                        pending=json.loads(invoke([*host,"state","--task",doc["offer"]["task"]]).stdout)
                        assert pending["execution_status"]=="pending" and pending["start_claim"]
                        assert doc["offer"]["revision"] is not None
                        register_drops += 1
                        self.close_connection=True
                        return
                if doc["status"]=="worker_turn_started" and drop_accept:
                    accept_drops += 1
                    self.close_connection=True
                    return
                if doc["status"]=="worker_recorded":
                    committed.append((doc["turn"],body["id"]))
                    if len(committed)==1:
                        # Commit succeeded in a coordinator process that has exited.
                        # Drop its successful acknowledgement, forcing another process.
                        self.close_connection=True
                        return
                data=json.dumps(doc).encode()
                self.send_response(200 if doc["status"] not in ["worker_refused","unavailable","input_refused"] else 403)
                self.send_header("Content-Length",str(len(data)))
                self.send_header("Content-Type","application/json")
                self.end_headers(); self.wfile.write(data)
            except Exception as e:
                errors.append(type(e).__name__); self.send_error(500)
    server=ThreadingHTTPServer(("127.0.0.1",0),Shim)
    tls=ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    tls.load_cert_chain(work/"server.pem",work/"server.key")
    server.socket=tls.wrap_socket(server.socket,server_side=True)
    thread=threading.Thread(target=server.serve_forever,daemon=True);thread.start()
    url=f"https://127.0.0.1:{server.server_address[1]}/worker"
    operator="d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a"
    project='[defaults]\nagent = "pi"\n[[projects]]\nid = "demo"\nname = "demo"\n'
    op=coordinator/"serve"/"operators"/operator
    op.mkdir(parents=True)
    (op/"config.toml").write_text(project)
    worker_cfg=work/"worker-config";worker_cfg.mkdir()
    (worker_cfg/"config.toml").write_text(project)
    worker_home=work/"worker-home";worker_home.mkdir()
    ticket=work/"ticket"
    provision=work/"provision.sh"
    provision.write_text("""#!/bin/sh
set -eu
umask 077
printf '%s\n' "$ALTITUDE_WORKER_NAME" "$ALTITUDE_WORKER_TOKEN" "$ALTITUDE_MASTER_TICKET" > "$TMPDIR/ticket"
""")
    provision.chmod(0o700)
    cfg.write_text(f'listen = "127.0.0.1:0"\n[store]\nkind = "sqlite"\n[workers]\nmax = 1\nhttps_url = "{url}"\nprovision = "{provision}"\ndeprovision = "true"\n')
    env.update(ALTITUDE_SCRIPTED_AGENT="1",SSL_CERT_FILE=str(work/"root.pem"))
    create=[*host,"task","create","--operator",operator,"--project","demo","--intent","Record a short summary of this workspace.","--delivery-id","fixture:1"]
    task=invoke(create)
    assert task.returncode==0,task.stderr
    task_id=task.stdout.strip().split()[-1]
    result=once({"type":"tick"})
    assert result=={"version":1,"status":"dispatched","task_id":task_id},result
    print("dispatched",task_id,flush=True)
    worker_name,token,endpoint=ticket.read_text().splitlines()
    ticket.unlink()
    assert endpoint==url and worker_name.startswith("https-")
    # A scheduler retry during provisioning must reuse the name and grant.
    assert once({"type":"tick"})==result
    assert ticket.read_text().splitlines()==[worker_name,token,endpoint]
    ticket.unlink()
    print("repeat tick reused worker name and grant",flush=True)
    def run_worker(root):
        cli=[binary,"serve","--data-dir",root,"worker","--yes","--name",worker_name,"--token",token,"--master",url]
        child=subprocess.Popen(cli,stdin=subprocess.DEVNULL,stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True,
            env={**env,"HOME":str(worker_home),"ALTITUDE_CONFIG_DIR":str(worker_cfg),"ALTITUDE_CACHE_DIR":str(work/"worker-cache")})
        try:
            try: stdout,stderr=child.communicate(timeout=90)
            except subprocess.TimeoutExpired:
                child.terminate(); stdout,stderr=child.communicate(timeout=6)
            assert token not in stdout+stderr
            print("worker statuses",statuses,"errors",errors,"exit",child.returncode,flush=True)
            if child.returncode!=0 or not committed:
                print("worker",child.returncode,stderr[-1250:],stdout[-750:])
            return child.returncode,stdout+stderr
        finally:
            if child.poll() is None: child.kill();child.wait()
    def history(path):
        with sqlite3.connect(path) as db:
            return [x[0] for x in db.execute("select event_type from task_event_logs order by sequence")]
    try:
        code,output=run_worker(worker)
        assert code!=0 and not errors and not committed and register_drops==1 and accept_drops==3
        journal,=worker.glob("turns/*/altitude.db")
        assert history(journal)==["intent_expressed"], "ran before acknowledged acceptance"
        print("lost initial offer left the claim pending; lost all Accept replies left worker journal unstarted",flush=True)
        drop_register=False
        drop_accept=False
        code,output=run_worker(worker)
        assert code!=0 and not errors and not committed
        before=history(journal)
        print("worker history",before,flush=True)
        if not ns.failed_restart:
            assert len(saved)==3 and before.count("turn_started")==before.count("turn_ended")==1
        else:
            assert not saved and before.count("start_claimed")==1 and "turn_started" not in before
        disconnected=False
        clone=work/"lost-journal";clone.mkdir()
        shutil.copy2(worker/"worker.key",clone/"worker.key")
        code,output=run_worker(clone)
        assert code!=0 and "lost its turn journal" in output and not list(clone.glob("turns/*/altitude.db"))
        assert not committed and not errors
        print("missing journal failed closed",flush=True)
        code,output=run_worker(worker)
        assert before==history(journal),"worker re-executed a recorded turn"
        if ns.failed_restart:
            assert code!=0 and "no completed portable checkpoint" in output
            assert not committed and not errors
            events=history(coordinator/"serve"/"altitude.db")
            print("coordinator events",events)
            assert events.count("turn_started")==1 and not events.count("turn_ended")
            print("PASS (negative path only): one attempted worker launch; worker restart and lost journal refused without duplicate execution. No result or completion.")
            raise SystemExit(0)
        assert code==0 and not errors
        assert len(committed)==2 and committed[0][0]==committed[1][0] and committed[0][1]!=committed[1][1],committed
        current=json.loads(invoke([*host,"state","--task",task_id]).stdout)
        assert current["has_capsule"] and not current["has_sandbox"],current
        assert current["execution_status"] in ("pending","paused")
        with sqlite3.connect(coordinator/"serve"/"altitude.db") as db:
            events=list(db.execute("select event_type,payload from task_event_logs where task_id=? order by sequence",(task_id,)))
        names=[e[0] for e in events]
        print("coordinator events",names)
        assert names.count("turn_started")==names.count("turn_ended")==names.count("agent_model_observed")==1
        assert any('"scripted-1"' in body for name,body in events if name=="agent_model_observed")
        path=Path(current["capsule_path"])
        with tarfile.open(path) as capsule:
            print("portable capsule",path.name,path.stat().st_size,"bytes",len(capsule.getmembers()),"entries")
        assert invoke(create).stdout.strip()==f"replayed {task_id}"
        assert "sandbox_releasing" in names
        other=invoke([*create[:-1],"fixture:2"])
        assert other.returncode==0
        next_id=other.stdout.strip().split()[-1]
        assert next_id!=task_id
        assert once({"type":"tick"})=={"version":1,"status":"dispatched","task_id":next_id}
        assert history(coordinator/"serve"/"altitude.db").count("sandbox_released")==1
        worker_name,token,endpoint=ticket.read_text().splitlines()
        ticket.unlink()
        (worker_cfg/"config.toml").write_text('[defaults]\nagent = "pi"\n')
        code,output=run_worker(worker)
        assert code!=0 and ("decide",None,"worker_turn_declined") in statuses
        rejected=json.loads(invoke([*host,"state","--task",next_id]).stdout)
        assert rejected["execution_status"]=="failed" and not rejected["has_sandbox"]
        assert not rejected["start_claim"] and not rejected["launching_sandbox_id"]
        assert rejected["releasing_sandbox_id"]==worker_name
        assert not errors
        print("PASS: lost offer/Accept replies, crash-safe single execution and exact result replay, signed prelaunch decline released capacity")
    finally:
        server.shutdown();server.server_close();thread.join(timeout=3)
